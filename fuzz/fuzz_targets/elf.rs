//! The ELF loader's header parser: whatever it accepts is safe to load.
#![no_main]
#![forbid(unsafe_code)]

use libfuzzer_sys::fuzz_target;
use mos_core::arch::Arch;
use mos_core::elf;
use mos_core::mm::PAGE;
use mos_core::mm::aspace::MMAP_MIN;

fuzz_target!(|data: &[u8]| {
    for (arch, machine) in [(Arch::X86_64, 62u16), (Arch::Aarch64, 183)] {
        let Ok(img) = elf::parse(data, arch) else { continue };
        assert_eq!(u16::from_le_bytes([data[18], data[19]]), machine);
        assert!(!img.segments.is_empty());
        assert!((1..=128).contains(&img.phnum) && img.phent >= 56);
        for s in &img.segments {
            assert!(s.filesz <= s.memsz);
            assert!(s.offset + s.filesz <= data.len() as u64, "segment data inside the file");
            assert!(s.vaddr >= PAGE && s.vaddr + s.memsz <= MMAP_MIN, "segment inside the user range");
            assert_eq!(s.offset % PAGE, s.vaddr % PAGE);
        }
    }
});
