//! Memory mapping calls.

use crate::abi;
use crate::errno::Errno;
use crate::fs::{Dev, Kind};
use crate::hal::Hal;
use crate::kernel::{Kernel, SysResult};
use crate::mm::{PAGE, Prot, VmaKind};
use crate::task::{FileKind, Pid};

impl<H: Hal> Kernel<H> {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn sys_mmap(&mut self, tid: Pid, addr: u64, len: u64, prot: u64, flags: u64, fd: i32, off: u64) -> SysResult {
        // exactly one of MAP_SHARED (1), MAP_PRIVATE (2), MAP_SHARED_VALIDATE (3)
        if len == 0 || !off.is_multiple_of(PAGE) || flags & 3 == 0 {
            return Err(Errno::EINVAL.into());
        }
        let shared = flags & 3 == abi::MAP_SHARED || flags & 3 == 3;
        let kind = if flags & abi::MAP_ANONYMOUS != 0 {
            VmaKind::Anon
        } else {
            let f = self.ofds.get(self.ofd_of(tid, fd)?).ok_or(Errno::EBADF)?;
            match &f.kind {
                FileKind::File(ino) => {
                    if shared && prot & 2 != 0 {
                        // writes would have to reach the file: not implemented
                        return Err(self.unsupported("mmap(MAP_SHARED, PROT_WRITE) of a file", 0x5000, Errno::ENODEV));
                    }
                    if !f.can_read() {
                        return Err(Errno::EACCES.into());
                    }
                    let Kind::File(blob) = &self.fs.get(*ino)?.kind else { return Err(Errno::ENODEV.into()) };
                    VmaKind::File { blob: blob.clone(), offset: off, limit: blob.len() as u64 }
                }
                FileKind::Dev(Dev::Zero) => VmaKind::Anon,
                _ => return Err(Errno::ENODEV.into()),
            }
        };
        let fixed = if flags & (abi::MAP_FIXED | abi::MAP_FIXED_NOREPLACE) != 0 {
            if !addr.is_multiple_of(PAGE) {
                return Err(Errno::EINVAL.into());
            }
            Some(addr)
        } else {
            None
        };
        let noreplace = flags & abi::MAP_FIXED_NOREPLACE != 0;
        let r = self.with_space(tid, |s, mm| {
            if noreplace {
                let end = addr.checked_add(crate::mm::page_up(len)).ok_or(Errno::ENOMEM)?;
                if s.vmas().any(|(start, v)| start < end && v.end > addr) {
                    return Err(Errno::EEXIST);
                }
            }
            s.map(mm, fixed, len, Prot::from_bits(prot), kind, "")
        })?;
        Ok(r)
    }

    pub(crate) fn sys_munmap(&mut self, tid: Pid, addr: u64, len: u64) -> SysResult {
        self.with_space(tid, |s, mm| s.unmap(mm, addr, len))?;
        Ok(0)
    }

    pub(crate) fn sys_mprotect(&mut self, tid: Pid, addr: u64, len: u64, prot: u64) -> SysResult {
        self.with_space(tid, |s, mm| s.protect(mm, addr, len, Prot::from_bits(prot)))?;
        Ok(0)
    }

    pub(crate) fn sys_brk(&mut self, tid: Pid, addr: u64) -> SysResult {
        self.with_space(tid, |s, mm| Ok(s.set_brk(mm, addr))).map_err(Into::into)
    }

    pub(crate) fn sys_mremap(&mut self, tid: Pid, old: u64, old_len: u64, new_len: u64, flags: u64) -> SysResult {
        if flags & !abi::MREMAP_MAYMOVE != 0 {
            return Err(self.unsupported("mremap flags other than MREMAP_MAYMOVE", 0x5001, Errno::EINVAL));
        }
        self.with_space(tid, |s, mm| s.remap(mm, old, old_len, new_len, flags & abi::MREMAP_MAYMOVE != 0)).map_err(Into::into)
    }

    pub(crate) fn sys_madvise(&mut self, tid: Pid, addr: u64, len: u64, advice: u64) -> SysResult {
        if !addr.is_multiple_of(PAGE) {
            return Err(Errno::EINVAL.into());
        }
        match advice {
            // the pages must read as zero (or as the file) afterwards
            abi::MADV_DONTNEED if len > 0 => self.with_space(tid, |s, mm| s.discard(mm, addr, len))?,
            // Everything else is a hint (MADV_FREE may free lazily, which
            // includes never): accepting it without acting is correct.
            _ => {}
        }
        Ok(0)
    }
}
