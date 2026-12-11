//! The PVH boot protocol's `hvm_start_info`, which QEMU's `-kernel` hands an
//! x86_64 kernel that carries a `XEN_ELFNOTE_PHYS32_ENTRY` note.

use crate::hal::PhysMem;

/// `hvm_start_info.magic`.
pub const MAGIC: u32 = 0x336e_c578;
/// Most RAM ranges [`Info`] records.
pub const MAX_RAM: usize = 16;
/// Memory map entry type for usable RAM.
const E820_RAM: u32 = 1;

/// What the kernel wants from the start info.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Info {
    /// `(start, end)` of usable RAM ranges (the first `ram_count`)
    pub ram: [(u64, u64); MAX_RAM],
    /// number of valid entries in `ram`
    pub ram_count: usize,
    /// `(start, end)` of the first boot module: the initrd
    pub initrd: Option<(u64, u64)>,
    /// physical address of the NUL-terminated command line (0: none)
    pub cmdline: u64,
}

fn u32_at(mem: &dyn PhysMem, pa: u64) -> u32 {
    let mut b = [0u8; 4];
    mem.read(pa, &mut b);
    u32::from_le_bytes(b)
}

/// Read the start info at physical address `pa`. `None` if the magic is
/// wrong.
pub fn parse(mem: &dyn PhysMem, pa: u64) -> Option<Info> {
    if u32_at(mem, pa) != MAGIC {
        return None;
    }
    let version = u32_at(mem, pa + 4);
    let nr_modules = u32_at(mem, pa + 12);
    let modlist = mem.read_u64(pa + 16);
    let mut info = Info { cmdline: mem.read_u64(pa + 24), ..Info::default() };
    if nr_modules > 0 && modlist != 0 {
        let (start, size) = (mem.read_u64(modlist), mem.read_u64(modlist + 8));
        info.initrd = Some((start, start.checked_add(size)?));
    }
    if version >= 1 {
        let memmap = mem.read_u64(pa + 40);
        let entries = u32_at(mem, pa + 48) as u64;
        for i in 0..entries.min(128) {
            let e = memmap + i * 24;
            let (addr, size, ty) = (mem.read_u64(e), mem.read_u64(e + 8), u32_at(mem, e + 16));
            if ty == E820_RAM && info.ram_count < MAX_RAM {
                info.ram[info.ram_count] = (addr, addr.saturating_add(size));
                info.ram_count += 1;
            }
        }
    }
    Some(info)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::FakeMem;

    #[test]
    fn start_info_with_a_module_and_a_memory_map() {
        let mut mem = FakeMem::default();
        let pa = 0x9000;
        mem.write(pa, &MAGIC.to_le_bytes());
        mem.write(pa + 4, &1u32.to_le_bytes());
        mem.write(pa + 12, &1u32.to_le_bytes());
        mem.write_u64(pa + 16, 0x9100);
        mem.write_u64(pa + 24, 0x9200);
        mem.write_u64(pa + 40, 0x9300);
        mem.write(pa + 48, &3u32.to_le_bytes());
        mem.write_u64(0x9100, 0x700_0000);
        mem.write_u64(0x9108, 0x1234);
        for (i, (addr, size, ty)) in [(0u64, 0x9fc00u64, 1u32), (0xf0000, 0x10000, 2), (0x10_0000, 0x7f0_0000, 1)].into_iter().enumerate() {
            let e = 0x9300 + i as u64 * 24;
            mem.write_u64(e, addr);
            mem.write_u64(e + 8, size);
            mem.write(e + 16, &ty.to_le_bytes());
        }
        let info = parse(&mem, pa).unwrap();
        assert_eq!(&info.ram[..info.ram_count], [(0, 0x9fc00), (0x10_0000, 0x800_0000)]);
        assert_eq!(info.initrd, Some((0x700_0000, 0x700_1234)));
        assert_eq!(info.cmdline, 0x9200);
    }

    #[test]
    fn version_zero_has_no_memory_map_and_bad_magic_is_rejected() {
        let mut mem = FakeMem::default();
        assert_eq!(parse(&mem, 0x1000), None);
        mem.write(0x1000, &MAGIC.to_le_bytes());
        let info = parse(&mem, 0x1000).unwrap();
        assert_eq!((info.ram_count, info.initrd, info.cmdline), (0, None, 0));
    }
}
