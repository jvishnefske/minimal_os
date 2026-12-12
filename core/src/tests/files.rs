//! Files, directories, descriptors, pipes, polling and the terminal.

use super::*;

const AT: u64 = abi::AT_FDCWD as u64;

fn regular_files_read_write_seek<F: TestFrame>() {
    let mut sim = Sim::<F>::boot();
    let fd = sim.open(1, "/tmp/f", abi::O_CREAT | abi::O_RDWR, 0o644);
    assert_eq!(fd, 3);
    assert_eq!(sim.write(1, fd, b"hello world"), 11);
    assert_eq!(sim.sys(1, Sys::Lseek, &[3, 6, 0]), 6);
    assert_eq!(sim.read(1, fd, 64).unwrap(), b"world");
    assert_eq!(sim.read(1, fd, 64).unwrap(), b"");
    // SEEK_END, SEEK_CUR and a bad whence
    assert_eq!(sim.sys(1, Sys::Lseek, &[3, (-5i64) as u64, 2]), 6);
    assert_eq!(sim.sys(1, Sys::Lseek, &[3, 1, 1]), 7);
    assert_eq!(sim.sys(1, Sys::Lseek, &[3, 0, 9]), err(Errno::EINVAL));
    assert_eq!(sim.sys(1, Sys::Lseek, &[3, (-100i64) as u64, 1]), err(Errno::EINVAL));
    // positional I/O does not move the offset
    let buf = sim.alloc(1, 16);
    assert_eq!(sim.sys(1, Sys::Pread64, &[3, buf, 5, 0]), 5);
    assert_eq!(sim.get(1, buf, 5), b"hello");
    let x = sim.put(1, b"J");
    assert_eq!(sim.sys(1, Sys::Pwrite64, &[3, x, 1, 0]), 1);
    assert_eq!(sim.sys(1, Sys::Lseek, &[3, 0, 1]), 7);
    assert_eq!(sim.slurp(1, "/tmp/f"), b"Jello world");
    // writing past the end leaves a hole of zeros
    assert_eq!(sim.sys(1, Sys::Lseek, &[3, 14, 0]), 14);
    assert_eq!(sim.write(1, fd, b"!"), 1);
    assert_eq!(sim.slurp(1, "/tmp/f"), b"Jello world\0\0\0!");
    assert_eq!(sim.sys(1, Sys::Ftruncate, &[3, 5]), 0);
    assert_eq!(sim.slurp(1, "/tmp/f"), b"Jello");
    assert_eq!(sim.sys(1, Sys::Fsync, &[3]), 0);
    assert_eq!(sim.sys(1, Sys::Close, &[3]), 0);
    assert_eq!(sim.sys(1, Sys::Close, &[3]), err(Errno::EBADF));
    assert_eq!(sim.read(1, 3, 1), Err(err(Errno::EBADF)));
    // O_APPEND, O_TRUNC, O_EXCL
    let fd = sim.open(1, "/tmp/f", abi::O_WRONLY | abi::O_APPEND, 0);
    assert_eq!(sim.write(1, fd, b"+"), 1);
    assert_eq!(sim.read(1, fd, 1), Err(err(Errno::EBADF)), "write-only");
    assert_eq!(sim.slurp(1, "/tmp/f"), b"Jello+");
    assert_eq!(sim.open(1, "/tmp/f", abi::O_CREAT | abi::O_EXCL, 0o600), err(Errno::EEXIST));
    let t = sim.open(1, "/tmp/f", abi::O_WRONLY | abi::O_TRUNC, 0);
    assert!(t > 0);
    assert_eq!(sim.slurp(1, "/tmp/f"), b"");
    let ro = sim.open(1, "/etc/motd", 0, 0);
    assert_eq!(sim.write(1, ro, b"x"), err(Errno::EBADF));
    assert_eq!(sim.open(1, "/tmp/missing/f", abi::O_CREAT, 0o600), err(Errno::ENOENT));
    assert_eq!(sim.open(1, "/etc/motd/x", 0, 0), err(Errno::ENOTDIR));
    assert_eq!(sim.open(1, "/tmp", abi::O_WRONLY, 0), err(Errno::EISDIR));
    assert_eq!(sim.sys(1, Sys::Openat, &[AT, 0x10, 0, 0]), err(Errno::EFAULT));
}

fn vectored_io_and_copies<F: TestFrame>() {
    let mut sim = Sim::<F>::boot();
    let fd = sim.open(1, "/tmp/v", abi::O_CREAT | abi::O_RDWR, 0o644) as u64;
    let (a, b) = (sim.put(1, b"abc"), sim.put(1, b"defg"));
    let iov = sim.put(1, &[a.to_le_bytes(), 3u64.to_le_bytes(), b.to_le_bytes(), 4u64.to_le_bytes()].concat());
    assert_eq!(sim.sys(1, Sys::Writev, &[fd, iov, 2]), 7);
    sim.sys(1, Sys::Lseek, &[fd, 0, 0]);
    let (x, y) = (sim.alloc(1, 2), sim.alloc(1, 16));
    let iov = sim.put(1, &[x.to_le_bytes(), 2u64.to_le_bytes(), y.to_le_bytes(), 16u64.to_le_bytes()].concat());
    assert_eq!(sim.sys(1, Sys::Readv, &[fd, iov, 2]), 7);
    assert_eq!((sim.get(1, x, 2), sim.get(1, y, 5)), (b"ab".to_vec(), b"cdefg".to_vec()));
    // copy_file_range and sendfile between two files
    let out = sim.open(1, "/tmp/copy", abi::O_CREAT | abi::O_RDWR, 0o644) as u64;
    sim.sys(1, Sys::Lseek, &[fd, 0, 0]);
    assert_eq!(sim.sys(1, Sys::CopyFileRange, &[fd, 0, out, 0, 100, 0]), 7);
    assert_eq!(sim.sys(1, Sys::CopyFileRange, &[fd, 0, out, 0, 100, 0]), 0, "at end of file");
    let off = sim.put(1, &2u64.to_le_bytes());
    assert_eq!(sim.sys(1, Sys::Sendfile, &[out, fd, off, 3]), 3);
    assert_eq!(sim.u64_at(1, off), 5);
    assert_eq!(sim.slurp(1, "/tmp/copy"), b"abcdefgcde");
    assert_eq!(sim.sys(1, Sys::Fallocate, &[out, 0, 0, 20]), 0);
    assert_eq!(sim.slurp(1, "/tmp/copy").len(), 20);
    assert_eq!(sim.sys(1, Sys::Fallocate, &[out, 3, 0, 20]), err(Errno::EOPNOTSUPP));
    assert_eq!(sim.sys(1, Sys::Fadvise64, &[out, 0, 0, 0]), 0);
    assert_eq!(sim.sys(1, Sys::Fgetxattr, &[out, 0, 0, 0]), err(Errno::EOPNOTSUPP));
}

fn stat_reports_type_size_and_times<F: TestFrame>() {
    let mut sim = Sim::<F>::boot();
    let st = sim.alloc(1, 256);
    let path = sim.s(1, "/etc/motd");
    assert_eq!(sim.sys(1, Sys::Newfstatat, &[AT, path, st, 0]), 0);
    assert_eq!(sim.u64_at(1, st + 48), 13, "st_size");
    let mode_at = if F::ARCH == Arch::X86_64 { 24 } else { 16 };
    assert_eq!(sim.u32_at(1, st + mode_at), abi::S_IFREG | 0o644);
    // the symlink itself, and through it
    let link = sim.s(1, "/etc/link");
    assert_eq!(sim.sys(1, Sys::Newfstatat, &[AT, link, st, abi::AT_SYMLINK_NOFOLLOW as u64]), 0);
    assert_eq!(sim.u32_at(1, st + mode_at) & abi::S_IFMT, abi::S_IFLNK);
    assert_eq!(sim.sys(1, Sys::Newfstatat, &[AT, link, st, 0]), 0);
    assert_eq!(sim.u32_at(1, st + mode_at) & abi::S_IFMT, abi::S_IFREG);
    // fstat and AT_EMPTY_PATH on a descriptor
    let fd = sim.open(1, "/etc", abi::o_directory(F::ARCH), 0) as u64;
    assert_eq!(sim.sys(1, Sys::Fstat, &[fd, st]), 0);
    assert_eq!(sim.u32_at(1, st + mode_at) & abi::S_IFMT, abi::S_IFDIR);
    let empty = sim.s(1, "");
    assert_eq!(sim.sys(1, Sys::Newfstatat, &[fd, empty, st, abi::AT_EMPTY_PATH as u64]), 0);
    assert_eq!(sim.sys(1, Sys::Newfstatat, &[fd, empty, st, 0]), err(Errno::ENOENT));
    // statx: mask, mode at offset 28, size at 40
    let motd = sim.s(1, "motd");
    assert_eq!(sim.sys(1, Sys::Statx, &[fd, motd, 0, 0x7ff, st]), 0);
    assert_eq!(u16::from_le_bytes(sim.get(1, st + 28, 2).try_into().unwrap()) as u32, abi::S_IFREG | 0o644);
    assert_eq!(sim.u64_at(1, st + 40), 13);
    let missing = sim.s(1, "/nope");
    assert_eq!(sim.sys(1, Sys::Statx, &[AT, missing, 0, 0x7ff, st]), err(Errno::ENOENT));
    assert_eq!(sim.sys(1, Sys::Newfstatat, &[AT, path, 0x10, 0]), err(Errno::EFAULT));
    // chmod, chown and utimensat change what stat reports
    assert_eq!(sim.sys(1, Sys::Fchmodat, &[AT, path, 0o600]), 0);
    assert_eq!(sim.sys(1, Sys::Fchownat, &[AT, path, 5, 6, 0]), 0);
    let times = sim.put(1, &[1000u64.to_le_bytes(), 0u64.to_le_bytes(), 2000u64.to_le_bytes(), 0u64.to_le_bytes()].concat());
    assert_eq!(sim.sys(1, Sys::Utimensat, &[AT, path, times, 0]), 0);
    assert_eq!(sim.sys(1, Sys::Newfstatat, &[AT, path, st, 0]), 0);
    assert_eq!(sim.u32_at(1, st + mode_at), abi::S_IFREG | 0o600);
    let (uid_at, mtime_at) = if F::ARCH == Arch::X86_64 { (28, 88) } else { (24, 88) };
    assert_eq!((sim.u32_at(1, st + uid_at), sim.u32_at(1, st + uid_at + 4)), (5, 6));
    assert_eq!(sim.u64_at(1, st + mtime_at), 2000);
    assert_eq!(sim.sys(1, Sys::Faccessat, &[AT, path, 4]), 0);
    assert_eq!(sim.sys(1, Sys::Faccessat, &[AT, missing, 0]), err(Errno::ENOENT));
    let sfs = sim.alloc(1, 128);
    assert_eq!(sim.sys(1, Sys::Statfs, &[path, sfs]), 0);
    assert_eq!(sim.u64_at(1, sfs), 0x0102_1994, "TMPFS_MAGIC");
    assert_eq!(sim.sys(1, Sys::Fstatfs, &[fd, sfs]), 0);
}

fn directories_links_and_renames<F: TestFrame>() {
    let mut sim = Sim::<F>::boot();
    let (d, f, g, l) = (sim.s(1, "/tmp/d"), sim.s(1, "/tmp/d/f"), sim.s(1, "/tmp/d/g"), sim.s(1, "/tmp/d/l"));
    assert_eq!(sim.sys(1, Sys::Mkdirat, &[AT, d, 0o755]), 0);
    assert_eq!(sim.sys(1, Sys::Mkdirat, &[AT, d, 0o755]), err(Errno::EEXIST));
    let fd = sim.open(1, "/tmp/d/f", abi::O_CREAT | abi::O_WRONLY, 0o644);
    sim.write(1, fd, b"x");
    let target = sim.s(1, "f");
    assert_eq!(sim.sys(1, Sys::Symlinkat, &[target, AT, l]), 0);
    assert_eq!(sim.sys(1, Sys::Symlinkat, &[target, AT, l]), err(Errno::EEXIST));
    let buf = sim.alloc(1, 64);
    assert_eq!(sim.sys(1, Sys::Readlinkat, &[AT, l, buf, 64]), 1);
    assert_eq!(sim.get(1, buf, 1), b"f");
    assert_eq!(sim.sys(1, Sys::Readlinkat, &[AT, f, buf, 64]), err(Errno::EINVAL));
    assert_eq!(sim.slurp(1, "/tmp/d/l"), b"x");
    assert_eq!(sim.open(1, "/tmp/d/l", abi::o_nofollow(F::ARCH), 0), err(Errno::ELOOP));
    assert_eq!(sim.sys(1, Sys::Linkat, &[AT, f, AT, g, 0]), 0);
    assert_eq!(sim.sys(1, Sys::Linkat, &[AT, d, AT, g, 0]), err(Errno::EPERM), "no hard links to directories");
    // getdents64: ".", "..", then the entries in name order
    let dfd = sim.open(1, "/tmp/d", abi::o_directory(F::ARCH), 0) as u64;
    let ents = sim.alloc(1, 512);
    let n = sim.sys(1, Sys::Getdents64, &[dfd, ents, 512]);
    assert!(n > 0);
    let raw = sim.get(1, ents, n as usize);
    let mut names = Vec::new();
    let mut off = 0;
    while off < raw.len() {
        let reclen = u16::from_le_bytes([raw[off + 16], raw[off + 17]]) as usize;
        let name = &raw[off + 19..off + reclen];
        names.push((String::from_utf8_lossy(&name[..name.iter().position(|&b| b == 0).unwrap()]).into_owned(), raw[off + 18]));
        off += reclen;
    }
    assert_eq!(names, [(".".into(), abi::DT_DIR), ("..".into(), abi::DT_DIR), ("f".into(), abi::DT_REG), ("g".into(), abi::DT_REG), ("l".into(), abi::DT_LNK)]);
    assert_eq!(sim.sys(1, Sys::Getdents64, &[dfd, ents, 512]), 0, "end of directory");
    assert_eq!(sim.sys(1, Sys::Lseek, &[dfd, 0, 0]), 0);
    assert_eq!(sim.sys(1, Sys::Getdents64, &[dfd, ents, 8]), err(Errno::EINVAL), "buffer too small for one entry");
    assert_eq!(sim.sys(1, Sys::Getdents64, &[1, ents, 512]), err(Errno::ENOTDIR));
    // rename over an existing file, then RENAME_NOREPLACE
    let h = sim.s(1, "/tmp/d/h");
    assert_eq!(sim.sys(1, Sys::Renameat2, &[AT, g, AT, h, 0]), 0);
    assert_eq!(sim.sys(1, Sys::Renameat2, &[AT, f, AT, h, abi::RENAME_NOREPLACE]), err(Errno::EEXIST));
    // f and h are two names of one file: renaming one to the other does nothing
    assert_eq!(sim.sys(1, Sys::Renameat2, &[AT, f, AT, h, 0]), 0);
    assert_eq!(sim.slurp(1, "/tmp/d/f"), b"x");
    // replacing a different file
    let other = sim.open(1, "/tmp/d/other", abi::O_CREAT | abi::O_WRONLY, 0o644);
    sim.write(1, other, b"other");
    let o = sim.s(1, "/tmp/d/other");
    assert_eq!(sim.sys(1, Sys::Renameat2, &[AT, o, AT, f, 0]), 0);
    assert_eq!(sim.slurp(1, "/tmp/d/f"), b"other");
    assert_eq!(sim.sys(1, Sys::Renameat2, &[AT, o, AT, h, 0]), err(Errno::ENOENT));
    assert_eq!(sim.sys(1, Sys::Renameat2, &[AT, h, AT, f, 4]), err(Errno::EINVAL), "RENAME_WHITEOUT");
    // a directory cannot move into itself
    let inside = sim.s(1, "/tmp/d/sub");
    assert_eq!(sim.sys(1, Sys::Renameat2, &[AT, d, AT, inside, 0]), err(Errno::EINVAL));
    // unlink and rmdir
    assert_eq!(sim.sys(1, Sys::Unlinkat, &[AT, d, 0]), err(Errno::EISDIR));
    assert_eq!(sim.sys(1, Sys::Unlinkat, &[AT, d, abi::AT_REMOVEDIR as u64]), err(Errno::ENOTEMPTY));
    assert_eq!(sim.sys(1, Sys::Unlinkat, &[AT, h, abi::AT_REMOVEDIR as u64]), err(Errno::ENOTDIR));
    assert_eq!(sim.sys(1, Sys::Unlinkat, &[AT, h, 0]), 0);
    assert_eq!(sim.sys(1, Sys::Unlinkat, &[AT, f, 0]), 0);
    assert_eq!(sim.sys(1, Sys::Unlinkat, &[AT, l, 0]), 0);
    assert_eq!(sim.sys(1, Sys::Unlinkat, &[AT, d, abi::AT_REMOVEDIR as u64]), 0);
    assert_eq!(sim.sys(1, Sys::Unlinkat, &[AT, d, abi::AT_REMOVEDIR as u64]), err(Errno::ENOENT));
    // an unlinked file lives on while it is open
    assert_eq!(sim.write(1, fd, b"still here"), 10);
    // mknod makes FIFOs, not devices
    let fifo = sim.s(1, "/tmp/fifo");
    assert_eq!(sim.sys(1, Sys::Mknodat, &[AT, fifo, (abi::S_IFIFO | 0o600) as u64, 0]), 0);
    assert_eq!(sim.sys(1, Sys::Mknodat, &[AT, fifo, (abi::S_IFCHR | 0o600) as u64, 0x103]), err(Errno::EPERM));
}

fn working_directory_and_relative_paths<F: TestFrame>() {
    let mut sim = Sim::<F>::boot();
    let buf = sim.alloc(1, 64);
    assert_eq!(sim.sys(1, Sys::Getcwd, &[buf, 64]), 2);
    assert_eq!(sim.get(1, buf, 2), b"/\0");
    let etc = sim.s(1, "/etc");
    assert_eq!(sim.sys(1, Sys::Chdir, &[etc]), 0);
    assert_eq!(sim.sys(1, Sys::Getcwd, &[buf, 64]), 5);
    assert_eq!(sim.sys(1, Sys::Getcwd, &[buf, 3]), err(Errno::ERANGE));
    assert_eq!(sim.slurp(1, "motd"), b"hello, world\n");
    assert_eq!(sim.slurp(1, "../etc/./link"), b"hello, world\n");
    let motd = sim.s(1, "/etc/motd");
    assert_eq!(sim.sys(1, Sys::Chdir, &[motd]), err(Errno::ENOTDIR));
    // openat relative to a directory descriptor; fchdir
    let bin = sim.open(1, "/bin", abi::o_directory(F::ARCH) | abi::O_PATH, 0) as u64;
    let init = sim.s(1, "init");
    assert!(sim.sys(1, Sys::Openat, &[bin, init, 0, 0]) > 0);
    assert_eq!(sim.sys(1, Sys::Openat, &[99, init, 0, 0]), err(Errno::EBADF));
    assert_eq!(sim.sys(1, Sys::Fchdir, &[bin]), 0);
    assert_eq!(sim.sys(1, Sys::Getcwd, &[buf, 64]), 5);
    assert_eq!(sim.get(1, buf, 5), b"/bin\0");
    // the umask applies to new files
    assert_eq!(sim.sys(1, Sys::Umask, &[0o077]), 0o022);
    let fd = sim.open(1, "/tmp/private", abi::O_CREAT, 0o666) as u64;
    let st = sim.alloc(1, 256);
    sim.sys(1, Sys::Fstat, &[fd, st]);
    assert_eq!(sim.u32_at(1, st + if F::ARCH == Arch::X86_64 { 24 } else { 16 }) & 0o777, 0o600);
}

fn descriptors_dup_and_close_on_exec<F: TestFrame>() {
    let mut sim = Sim::<F>::boot();
    let fd = sim.open(1, "/tmp/f", abi::O_CREAT | abi::O_RDWR | abi::O_CLOEXEC, 0o644) as u64;
    assert_eq!(sim.sys(1, Sys::Fcntl, &[fd, abi::F_GETFD]), 1);
    let d = sim.sys(1, Sys::Dup, &[fd]) as u64;
    assert_eq!(d, fd + 1);
    assert_eq!(sim.sys(1, Sys::Fcntl, &[d, abi::F_GETFD]), 0, "dup clears close-on-exec");
    // duplicates share the file offset
    sim.write(1, fd as i64, b"abc");
    assert_eq!(sim.sys(1, Sys::Lseek, &[d, 0, 1]), 3);
    assert_eq!(sim.sys(1, Sys::Dup3, &[fd, 10, abi::O_CLOEXEC as u64]), 10);
    assert_eq!(sim.sys(1, Sys::Fcntl, &[10, abi::F_GETFD]), 1);
    assert_eq!(sim.sys(1, Sys::Dup3, &[fd, fd, 0]), err(Errno::EINVAL));
    assert_eq!(sim.sys(1, Sys::Dup3, &[77, 5, 0]), err(Errno::EBADF));
    assert_eq!(sim.sys(1, Sys::Fcntl, &[fd, abi::F_DUPFD, 20]), 20);
    assert_eq!(sim.sys(1, Sys::Fcntl, &[fd, abi::F_DUPFD_CLOEXEC, 20]), 21);
    assert_eq!(sim.sys(1, Sys::Fcntl, &[fd, abi::F_SETFD, 0]), 0);
    assert_eq!(sim.sys(1, Sys::Fcntl, &[fd, abi::F_GETFD]), 0);
    let fl = sim.sys(1, Sys::Fcntl, &[fd, abi::F_GETFL]) as u32;
    assert_eq!(fl & abi::O_ACCMODE, abi::O_RDWR);
    assert_eq!(sim.sys(1, Sys::Fcntl, &[fd, abi::F_SETFL, abi::O_APPEND as u64]), 0);
    assert_ne!(sim.sys(1, Sys::Fcntl, &[fd, abi::F_GETFL]) as u32 & abi::O_APPEND, 0);
    assert_eq!(sim.sys(1, Sys::Fcntl, &[fd, 999]), err(Errno::EINVAL));
    assert_eq!(sim.sys(1, Sys::Fcntl, &[fd, 1032]), err(Errno::EBADF), "F_GETPIPE_SZ on a file");
    assert_eq!(sim.sys(1, Sys::Flock, &[fd, 2]), 0);
    assert_eq!(sim.sys(1, Sys::Flock, &[88, 2]), err(Errno::EBADF));
    assert_eq!(sim.sys(1, Sys::CloseRange, &[20, 21, 0]), 0);
    assert_eq!(sim.sys(1, Sys::Fcntl, &[21, abi::F_GETFD]), err(Errno::EBADF));
    assert!(sim.console().contains("unsupported: fcntl command"));
}

fn pipes_block_wake_and_report_hangups<F: TestFrame>() {
    let mut sim = Sim::<F>::boot();
    let fds = sim.alloc(1, 8);
    assert_eq!(sim.sys(1, Sys::Pipe2, &[fds, 0]), 0);
    let (r, w) = (sim.u32_at(1, fds) as i64, sim.u32_at(1, fds + 4) as i64);
    assert_eq!(sim.write(1, w, b"ping"), 4);
    assert_eq!(sim.read(1, r, 2).unwrap(), b"pi");
    assert_eq!(sim.read(1, r, 64).unwrap(), b"ng");
    assert_eq!(sim.sys(1, Sys::Fcntl, &[r as u64, 1032]), 65536);
    assert_eq!(sim.sys(1, Sys::Fcntl, &[r as u64, 1031, 4096]), 65536);
    assert_eq!(sim.sys(1, Sys::Fcntl, &[r as u64, 1031, 1 << 30]), err(Errno::ENOMEM));
    assert_eq!(sim.sys(1, Sys::Lseek, &[r as u64, 0, 0]), err(Errno::ESPIPE));
    // a second thread blocks in read until the first writes
    let word = sim.alloc(1, 8);
    let t = sim.thread(1, word);
    let buf = sim.alloc(1, 16);
    assert_eq!(sim.try_sys(t, Sys::Read, &[r as u64, buf, 16]), None);
    assert!(sim.blocked(t));
    assert_eq!(sim.write(1, w, b"late"), 4);
    assert_eq!(sim.woke(t), 4);
    assert_eq!(sim.get(1, buf, 4), b"late");
    // a full pipe blocks the writer until the reader drains it
    let big = sim.alloc(1, 0x1000);
    let mut total = 0;
    while let Some(n) = sim.try_sys(1, Sys::Write, &[w as u64, big, 0x1000]) {
        total += n;
    }
    assert_eq!(total, 65536);
    assert_eq!(sim.sys(t, Sys::Read, &[r as u64, big, 0x1000]), 0x1000);
    assert_eq!(sim.woke(1), 0x1000);
    // non-blocking ends answer EAGAIN instead
    assert_eq!(sim.sys(t, Sys::Fcntl, &[w as u64, abi::F_SETFL, abi::O_NONBLOCK as u64]), 0);
    assert_eq!(sim.sys(t, Sys::Write, &[w as u64, big, 0x1000]), err(Errno::EAGAIN));
    // FIONREAD counts the buffered bytes
    let n = sim.alloc(1, 4);
    assert_eq!(sim.sys(1, Sys::Ioctl, &[r as u64, abi::FIONREAD, n]), 0);
    assert_eq!(sim.u32_at(1, n), 65536);
    // closing the write end: the reader drains, then sees end of file
    assert_eq!(sim.sys(1, Sys::Close, &[w as u64]), 0);
    let mut drained = 0;
    loop {
        let n = sim.sys(1, Sys::Read, &[r as u64, big, 0x1000]);
        if n == 0 {
            break;
        }
        drained += n;
    }
    assert_eq!(drained, 65536);
    // closing the read end: the writer gets EPIPE and SIGPIPE
    assert_eq!(sim.sys(1, Sys::Pipe2, &[fds, abi::O_CLOEXEC as u64]), 0);
    let (r2, w2) = (sim.u32_at(1, fds) as u64, sim.u32_at(1, fds + 4) as i64);
    assert_eq!(sim.sys(1, Sys::Fcntl, &[r2, abi::F_GETFD]), 1);
    let ign = sim.put(1, &[abi::SIG_IGN.to_le_bytes(), [0; 8], [0; 8], [0; 8]].concat());
    assert_eq!(sim.sys(1, Sys::RtSigaction, &[abi::SIGPIPE as u64, ign, 0, 8]), 0);
    sim.sys(1, Sys::Close, &[r2]);
    assert_eq!(sim.write(1, w2, b"x"), err(Errno::EPIPE));
    assert_eq!(sim.sys(1, Sys::Pipe2, &[fds, 0x80]), err(Errno::EINVAL));
    assert_eq!(sim.sys(1, Sys::Pipe2, &[0x10, 0]), err(Errno::EFAULT));
}

fn splice_moves_bytes_between_pipes_and_files<F: TestFrame>() {
    let mut sim = Sim::<F>::boot();
    let fds = sim.alloc(1, 8);
    sim.sys(1, Sys::Pipe2, &[fds, 0]);
    let (r, w) = (sim.u32_at(1, fds) as u64, sim.u32_at(1, fds + 4) as u64);
    let file = sim.open(1, "/etc/motd", 0, 0) as u64;
    assert_eq!(sim.sys(1, Sys::Splice, &[file, 0, w, 0, 100, 0]), 13);
    let out = sim.open(1, "/tmp/out", abi::O_CREAT | abi::O_WRONLY, 0o644) as u64;
    assert_eq!(sim.sys(1, Sys::Splice, &[r, 0, out, 0, 100, 0]), 13);
    assert_eq!(sim.slurp(1, "/tmp/out"), b"hello, world\n");
    assert_eq!(sim.sys(1, Sys::Splice, &[file, 0, out, 0, 100, 0]), err(Errno::EINVAL), "neither end is a pipe");
}

fn fifos_connect_readers_and_writers<F: TestFrame>() {
    let mut sim = Sim::<F>::boot();
    let fifo = sim.s(1, "/tmp/fifo");
    assert_eq!(sim.sys(1, Sys::Mknodat, &[AT, fifo, (abi::S_IFIFO | 0o600) as u64, 0]), 0);
    // opening for reading blocks until there is a writer
    let child = sim.fork(1);
    let p = sim.s(child, "/tmp/fifo");
    assert_eq!(sim.try_sys(child, Sys::Openat, &[AT, p, 0, 0]), None);
    let w = sim.open(1, "/tmp/fifo", abi::O_WRONLY, 0);
    assert!(w > 0);
    let r = sim.woke(child);
    assert!(r > 0);
    assert_eq!(sim.write(1, w, b"through the fifo"), 16);
    assert_eq!(sim.read(child, r, 64).unwrap(), b"through the fifo");
    assert_eq!(sim.open(1, "/tmp/fifo", abi::O_RDWR, 0), err(Errno::EINVAL));
    // a writer waits for a reader too; non-blocking, it gets ENXIO at once
    let other = sim.s(1, "/tmp/fifo2");
    assert_eq!(sim.sys(1, Sys::Mknodat, &[AT, other, (abi::S_IFIFO | 0o600) as u64, 0]), 0);
    assert_eq!(sim.open(1, "/tmp/fifo2", abi::O_WRONLY | abi::O_NONBLOCK, 0), err(Errno::ENXIO));
    let p2 = sim.s(child, "/tmp/fifo2");
    assert_eq!(sim.try_sys(child, Sys::Openat, &[AT, p2, abi::O_WRONLY as u64, 0]), None);
    let r2 = sim.open(1, "/tmp/fifo2", abi::O_NONBLOCK, 0);
    assert!(r2 > 0 && sim.woke(child) > 0);
    assert!(sim.k.fifo_wait.is_empty());
}

fn poll_select_and_epoll_report_readiness<F: TestFrame>() {
    let mut sim = Sim::<F>::boot();
    let fds = sim.alloc(1, 8);
    sim.sys(1, Sys::Pipe2, &[fds, 0]);
    let (r, w) = (sim.u32_at(1, fds), sim.u32_at(1, fds + 4));
    // ppoll: the write end is ready, the read end is not; a zero timeout returns at once
    let pfd = |fd: u32, ev: u16| [fd.to_le_bytes().to_vec(), ev.to_le_bytes().to_vec(), vec![0, 0]].concat();
    let set = sim.put(1, &[pfd(r, abi::POLLIN), pfd(w, abi::POLLOUT), pfd(99, abi::POLLIN)].concat());
    let zero = sim.put(1, &[0u8; 16]);
    assert_eq!(sim.sys(1, Sys::Ppoll, &[set, 3, zero, 0, 8]), 2);
    let revents = |sim: &mut Sim<F>, i: u64| u16::from_le_bytes(sim.get(1, set + i * 8 + 6, 2).try_into().unwrap());
    assert_eq!([revents(&mut sim, 0), revents(&mut sim, 1), revents(&mut sim, 2)], [0, abi::POLLOUT, abi::POLLNVAL]);
    // with a timeout and nothing ready, it sleeps that long
    let only_r = sim.put(1, &pfd(r, abi::POLLIN));
    let ts = sim.put(1, &[0u64.to_le_bytes(), 5_000_000u64.to_le_bytes()].concat());
    assert_eq!(sim.try_sys(1, Sys::Ppoll, &[only_r, 1, ts, 0, 8]), None);
    sim.advance(4_000_000);
    assert!(sim.blocked(1));
    sim.advance(2_000_000);
    assert_eq!(sim.woke(1), 0);
    // without one, it waits for data from another thread
    let word = sim.alloc(1, 8);
    let t = sim.thread(1, word);
    assert_eq!(sim.try_sys(1, Sys::Ppoll, &[only_r, 1, 0, 0, 8]), None);
    assert_eq!(sim.write(t, w as i64, b"x"), 1);
    assert_eq!(sim.woke(1), 1);
    assert_eq!(u16::from_le_bytes(sim.get(1, only_r + 6, 2).try_into().unwrap()), abi::POLLIN);
    // pselect6 on the same descriptors
    let mut bits = [0u8; 8];
    bits[r as usize / 8] |= 1 << (r % 8);
    let rset = sim.put(1, &bits);
    assert_eq!(sim.sys(1, Sys::Pselect6, &[r as u64 + 1, rset, 0, 0, zero, 0]), 1);
    assert_ne!(sim.get(1, rset, 1)[0] & (1 << r), 0);
    // epoll: level triggered, with user data
    let ep = sim.sys(1, Sys::EpollCreate1, &[0]) as u64;
    // struct epoll_event is packed on x86_64 only
    let data_at = if F::ARCH == Arch::X86_64 { 4 } else { 8 };
    let mut event = vec![0u8; 16];
    event[..4].copy_from_slice(&1u32.to_le_bytes());
    event[data_at as usize..data_at as usize + 8].copy_from_slice(&0xfeed_u64.to_le_bytes());
    let ev = sim.put(1, &event);
    assert_eq!(sim.sys(1, Sys::EpollCtl, &[ep, abi::EPOLL_CTL_ADD, r as u64, ev]), 0);
    assert_eq!(sim.sys(1, Sys::EpollCtl, &[ep, abi::EPOLL_CTL_ADD, r as u64, ev]), err(Errno::EEXIST));
    assert_eq!(sim.sys(1, Sys::EpollCtl, &[ep, abi::EPOLL_CTL_ADD, 99, ev]), err(Errno::EBADF));
    let out = sim.alloc(1, 64);
    assert_eq!(sim.sys(1, Sys::EpollPwait, &[ep, out, 4, 0, 0]), 1);
    assert_eq!((sim.u32_at(1, out), sim.u64_at(1, out + data_at)), (1, 0xfeed));
    assert_eq!(sim.read(1, r as i64, 8).unwrap(), b"x");
    assert_eq!(sim.sys(1, Sys::EpollPwait, &[ep, out, 4, 0, 0]), 0);
    assert_eq!(sim.try_sys(1, Sys::EpollPwait, &[ep, out, 4, u64::MAX, 0]), None, "waits forever");
    assert_eq!(sim.write(t, w as i64, b"y"), 1);
    assert_eq!(sim.woke(1), 1);
    assert_eq!(sim.sys(1, Sys::EpollCtl, &[ep, abi::EPOLL_CTL_DEL, r as u64, 0]), 0);
    assert_eq!(sim.sys(1, Sys::EpollCtl, &[ep, abi::EPOLL_CTL_DEL, r as u64, 0]), err(Errno::ENOENT));
    assert_eq!(sim.sys(1, Sys::EpollPwait, &[ep, out, 4, 0, 0]), 0);
    assert_eq!(sim.sys(1, Sys::EpollPwait, &[r as u64, out, 4, 0, 0]), err(Errno::EINVAL));
    // eventfd: a counter that is readable when non-zero
    let efd = sim.sys(1, Sys::Eventfd2, &[3, abi::O_NONBLOCK as u64]);
    assert_eq!(sim.read(1, efd, 8).unwrap(), 3u64.to_le_bytes());
    assert_eq!(sim.read(1, efd, 8), Err(err(Errno::EAGAIN)));
    assert_eq!(sim.write(1, efd, &5u64.to_le_bytes()), 8);
    assert_eq!(sim.write(1, efd, &2u64.to_le_bytes()), 8);
    assert_eq!(sim.read(1, efd, 8).unwrap(), 7u64.to_le_bytes());
    assert_eq!(sim.read(1, efd, 4), Err(err(Errno::EINVAL)));
}

fn the_console_is_a_terminal<F: TestFrame>() {
    let mut sim = Sim::<F>::boot();
    assert_eq!(sim.write(1, 1, b"to the console\n"), 15);
    assert!(sim.console().ends_with("to the console\r\n"), "output is post-processed: {:?}", sim.console());
    // a canonical read waits for a whole line, which is echoed
    let buf = sim.alloc(1, 64);
    assert_eq!(sim.try_sys(1, Sys::Read, &[0, buf, 64]), None);
    sim.type_keys(b"ab");
    assert!(sim.blocked(1));
    sim.type_keys(b"c\x7fd\n");
    assert_eq!(sim.woke(1), 4);
    assert_eq!(sim.get(1, buf, 4), b"abd\n");
    assert!(sim.console().contains("abc\x08 \x08d\r\n"), "{:?}", sim.console());
    // termios: 36 bytes on TCGETS; raw mode delivers bytes as they come
    let tio = sim.alloc(1, 64);
    assert_eq!(sim.sys(1, Sys::Ioctl, &[0, abi::TCGETS, tio]), 0);
    let mut raw = sim.get(1, tio, 36);
    let lflag = u32::from_le_bytes(raw[12..16].try_into().unwrap());
    assert_ne!(lflag & 0o12, 0, "ICANON and ECHO are on by default");
    raw[12..16].copy_from_slice(&(lflag & !0o12).to_le_bytes());
    let new = sim.put(1, &raw);
    assert_eq!(sim.sys(1, Sys::Ioctl, &[0, abi::TCSETS, new]), 0);
    sim.type_keys(b"x");
    assert_eq!(sim.read(1, 0, 8).unwrap(), b"x");
    // window size, foreground process group (init's once it has made the
    // console its controlling terminal), and things that are not terminals
    let ws = sim.alloc(1, 8);
    assert_eq!(sim.sys(1, Sys::Ioctl, &[1, abi::TIOCGWINSZ, ws]), 0);
    assert_eq!(sim.get(1, ws, 4), [24, 0, 80, 0]);
    let pg = sim.alloc(1, 4);
    assert_eq!(sim.sys(1, Sys::Ioctl, &[1, abi::TIOCSCTTY, 0]), 0);
    assert_eq!(sim.sys(1, Sys::Ioctl, &[1, abi::TIOCGPGRP, pg]), 0);
    assert_eq!(sim.u32_at(1, pg), 1);
    let file = sim.open(1, "/etc/motd", 0, 0) as u64;
    assert_eq!(sim.sys(1, Sys::Ioctl, &[file, abi::TCGETS, tio]), err(Errno::ENOTTY));
    assert_eq!(sim.sys(1, Sys::Ioctl, &[0, 0x9999, 0]), err(Errno::ENOTTY));
    assert_eq!(sim.sys(1, Sys::Ioctl, &[77, abi::TCGETS, tio]), err(Errno::EBADF));
    // /dev/tty and /dev/console name the same terminal
    let tty = sim.open(1, "/dev/tty", abi::O_RDWR, 0);
    assert_eq!(sim.write(1, tty, b"via tty"), 7);
    assert!(sim.console().ends_with("via tty"));
}

fn device_and_proc_files<F: TestFrame>() {
    let mut sim = Sim::<F>::boot();
    let null = sim.open(1, "/dev/null", abi::O_RDWR, 0);
    assert_eq!(sim.write(1, null, b"gone"), 4);
    assert_eq!(sim.read(1, null, 8).unwrap(), b"");
    let zero = sim.open(1, "/dev/zero", 0, 0);
    assert_eq!(sim.read(1, zero, 4).unwrap(), [0; 4]);
    let full = sim.open(1, "/dev/full", abi::O_WRONLY, 0);
    assert_eq!(sim.write(1, full, b"x"), err(Errno::ENOSPC));
    let rnd = sim.open(1, "/dev/urandom", 0, 0);
    let (a, b) = (sim.read(1, rnd, 16).unwrap(), sim.read(1, rnd, 16).unwrap());
    assert!(a != b && a != [0; 16]);
    let text = |sim: &mut Sim<F>, p: &str| String::from_utf8(sim.slurp(1, p)).unwrap();
    let maps = text(&mut sim, "/proc/self/maps");
    assert!(maps.contains("[stack]") && maps.contains("r-xp") && maps.contains("[exe]"), "{maps}");
    assert_eq!(sim.slurp(1, "/proc/self/cmdline"), b"/bin/init\0");
    let status = text(&mut sim, "/proc/self/status");
    assert!(status.contains("Name:\tinit\n") && status.contains("Pid:\t1\n"), "{status}");
    assert!(text(&mut sim, "/proc/self/stat").starts_with("1 (init) R 0 "));
    assert!(text(&mut sim, "/proc/mounts").starts_with("rootfs / "));
    assert!(text(&mut sim, "/proc/meminfo").contains("MemTotal:"));
    assert!(text(&mut sim, "/proc/uptime").contains('.'));
    assert!(text(&mut sim, "/proc/version").starts_with("Linux version"));
    assert_eq!(text(&mut sim, "/proc/sys/kernel/hostname"), "mos\n");
    let buf = sim.alloc(1, 64);
    let exe = sim.s(1, "/proc/self/exe");
    assert_eq!(sim.sys(1, Sys::Readlinkat, &[AT, exe, buf, 64]), 9);
    assert_eq!(sim.get(1, buf, 9), b"/bin/init");
    // /proc/self/fd lists the open descriptors as links
    let fd0 = sim.s(1, "/proc/self/fd/0");
    assert_eq!(sim.sys(1, Sys::Readlinkat, &[AT, fd0, buf, 64]), 12);
    assert_eq!(sim.get(1, buf, 12), b"/dev/console");
    // ... to the canonical path, whatever name the file was opened by
    let chdir = sim.s(1, "/etc");
    sim.sys(1, Sys::Chdir, &[chdir]);
    let via_link = sim.open(1, "../etc/./link", abi::O_PATH, 0);
    let fdn = sim.s(1, &format!("/proc/self/fd/{via_link}"));
    assert_eq!(sim.sys(1, Sys::Readlinkat, &[AT, fdn, buf, 64]), 9);
    assert_eq!(sim.get(1, buf, 9), b"/etc/motd");
    assert_eq!(sim.slurp(1, &format!("/proc/self/fd/{via_link}")), b"hello, world\n");
    let gone = sim.open(1, "/tmp/gone", abi::O_CREAT, 0o600);
    let (g, gn) = (sim.s(1, "/tmp/gone"), sim.s(1, &format!("/proc/self/fd/{gone}")));
    sim.sys(1, Sys::Unlinkat, &[AT, g, 0]);
    assert_eq!(sim.sys(1, Sys::Readlinkat, &[AT, gn, buf, 64]), 19);
    assert_eq!(sim.get(1, buf, 19), b"/tmp/gone (deleted)");
    // mounts: /proc and /dev are there from boot (EBUSY, which init
    // programs ignore), a tmpfs mounts on an empty directory, anything
    // else is ENODEV
    let src = sim.s(1, "none");
    let empty = sim.s(1, "/run");
    for (kind, target, want) in [
        ("proc", "/proc", err(Errno::EBUSY)),
        ("devtmpfs", "/dev", err(Errno::EBUSY)),
        ("tmpfs", "/run", 0),
        ("tmpfs", "/etc", err(Errno::EBUSY)),
        ("tmpfs", "/etc/motd", err(Errno::ENOTDIR)),
        ("proc", "/run", err(Errno::ENODEV)),
        ("sysfs", "/sys", err(Errno::ENODEV)),
        ("ext4", "/run", err(Errno::ENODEV)),
    ] {
        let (k, t) = (sim.s(1, kind), sim.s(1, target));
        assert_eq!(sim.sys(1, Sys::Mount, &[src, t, k, 0, 0]), want, "{kind} on {target}");
    }
    assert_eq!(sim.sys(1, Sys::Umount2, &[empty, 0]), 0);
    assert_eq!(sim.sys(1, Sys::Umount2, &[empty, 0]), err(Errno::EINVAL), "no longer a mount point");
    assert_eq!(sim.sys(1, Sys::Sync, &[]), 0);
    assert!(sim.console().contains("unsupported: mount of type \"sysfs\""));
}

both_arches!(
    regular_files_read_write_seek,
    vectored_io_and_copies,
    stat_reports_type_size_and_times,
    directories_links_and_renames,
    working_directory_and_relative_paths,
    descriptors_dup_and_close_on_exec,
    pipes_block_wake_and_report_hangups,
    splice_moves_bytes_between_pipes_and_files,
    fifos_connect_readers_and_writers,
    poll_select_and_epoll_report_readiness,
    the_console_is_a_terminal,
    device_and_proc_files,
);
