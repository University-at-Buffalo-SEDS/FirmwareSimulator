use crate::layout::MemoryLayout;
use anyhow::{ensure, Context, Result};
use std::{fs, path::Path};

const PT_LOAD: u32 = 1;
const ELF32_HEADER_SIZE: usize = 52;
const ELF32_PROGRAM_HEADER_SIZE: usize = 32;

pub fn validate_elf(path: &Path, memory: &MemoryLayout, label: &str) -> Result<()> {
    let bytes =
        fs::read(path).with_context(|| format!("reading {label} ELF {}", path.display()))?;
    ensure!(
        bytes.len() >= ELF32_HEADER_SIZE,
        "{label} ELF header is truncated"
    );
    ensure!(&bytes[0..4] == b"\x7fELF", "{label} is not an ELF file");
    ensure!(bytes[4] == 1, "{label} must be a 32-bit ELF");
    ensure!(bytes[5] == 1, "{label} must be a little-endian ELF");

    let entry = u32_at(&bytes, 24)? as u64;
    ensure!(
        fits_flash(entry, 1, memory),
        "{label} entry point 0x{entry:08x} is outside physical flash"
    );
    let phoff = u32_at(&bytes, 28)? as usize;
    let phentsize = u16_at(&bytes, 42)? as usize;
    let phnum = u16_at(&bytes, 44)? as usize;
    ensure!(
        phentsize >= ELF32_PROGRAM_HEADER_SIZE,
        "{label} ELF program header is too small"
    );
    ensure!(phnum > 0, "{label} ELF has no program headers");

    for index in 0..phnum {
        let offset = phoff
            .checked_add(
                index
                    .checked_mul(phentsize)
                    .context("ELF program header overflow")?,
            )
            .context("ELF program header overflow")?;
        ensure!(
            offset + ELF32_PROGRAM_HEADER_SIZE <= bytes.len(),
            "{label} ELF program header is truncated"
        );
        if u32_at(&bytes, offset)? != PT_LOAD {
            continue;
        }
        let file_offset = u32_at(&bytes, offset + 4)? as u64;
        let virtual_address = u32_at(&bytes, offset + 8)? as u64;
        let physical_address = u32_at(&bytes, offset + 12)? as u64;
        let file_size = u32_at(&bytes, offset + 16)? as u64;
        let memory_size = u32_at(&bytes, offset + 20)? as u64;
        ensure!(
            file_size <= memory_size,
            "{label} ELF LOAD {index} has filesz larger than memsz"
        );
        ensure!(
            file_offset
                .checked_add(file_size)
                .is_some_and(|end| end <= bytes.len() as u64),
            "{label} ELF LOAD {index} data is truncated"
        );
        ensure!(
            fits_physical(virtual_address, memory_size, memory),
            "{label} ELF LOAD {index} virtual range 0x{virtual_address:08x}..0x{:08x} exceeds every physical flash/RAM region",
            virtual_address.saturating_add(memory_size)
        );
        if file_size > 0 {
            ensure!(
                fits_physical(physical_address, file_size, memory),
                "{label} ELF LOAD {index} load range 0x{physical_address:08x}..0x{:08x} exceeds every physical flash/RAM region",
                physical_address.saturating_add(file_size)
            );
        }
    }
    Ok(())
}

pub fn reset_vector(path: &Path, memory: &MemoryLayout, label: &str) -> Result<(u32, u32, u32)> {
    let bytes =
        fs::read(path).with_context(|| format!("reading {label} ELF {}", path.display()))?;
    ensure!(
        bytes.len() >= ELF32_HEADER_SIZE,
        "{label} ELF header is truncated"
    );
    ensure!(
        &bytes[0..6] == b"\x7fELF\x01\x01",
        "{label} must be a 32-bit little-endian ELF"
    );
    let entry = u32_at(&bytes, 24)?;
    let phoff = u32_at(&bytes, 28)? as usize;
    let phentsize = u16_at(&bytes, 42)? as usize;
    let phnum = u16_at(&bytes, 44)? as usize;
    ensure!(
        phentsize >= ELF32_PROGRAM_HEADER_SIZE,
        "{label} ELF program header is too small"
    );
    ensure!(phnum > 0, "{label} ELF has no program headers");
    for index in 0..phnum {
        let header = program_header_offset(phoff, phentsize, index, bytes.len(), label)?;
        if u32_at(&bytes, header)? != PT_LOAD {
            continue;
        }
        let file_offset = u32_at(&bytes, header + 4)? as usize;
        let physical_address = u32_at(&bytes, header + 12)?;
        let file_size = u32_at(&bytes, header + 16)? as usize;
        let file_end = file_offset
            .checked_add(file_size)
            .context("ELF segment overflow")?;
        ensure!(
            file_end <= bytes.len(),
            "{label} ELF LOAD {index} data is truncated"
        );
        if file_size < 8 {
            continue;
        }
        for offset in (file_offset..=file_end - 8).step_by(4) {
            let msp = u32_at(&bytes, offset)?;
            let reset = u32_at(&bytes, offset + 4)?;
            let valid_msp = memory.ram_regions.iter().any(|region| {
                let msp = msp as u64;
                msp >= region.base && msp <= region.base.saturating_add(region.size)
            });
            if valid_msp && reset == entry {
                let vector_table = physical_address
                    .checked_add((offset - file_offset) as u32)
                    .context("vector table address overflow")?;
                return Ok((msp, reset, vector_table));
            }
        }
    }
    anyhow::bail!("{label} ELF has no vector table whose reset handler matches entry 0x{entry:08x}")
}

pub fn flash_image(path: &Path, memory: &MemoryLayout, label: &str) -> Result<Vec<u8>> {
    let bytes =
        fs::read(path).with_context(|| format!("reading {label} ELF {}", path.display()))?;
    ensure!(
        bytes.len() >= ELF32_HEADER_SIZE && &bytes[0..6] == b"\x7fELF\x01\x01",
        "{label} must be a 32-bit little-endian ELF"
    );
    let phoff = u32_at(&bytes, 28)? as usize;
    let phentsize = u16_at(&bytes, 42)? as usize;
    let phnum = u16_at(&bytes, 44)? as usize;
    ensure!(
        phentsize >= ELF32_PROGRAM_HEADER_SIZE,
        "{label} ELF program header is too small"
    );
    ensure!(phnum > 0, "{label} ELF has no program headers");
    let mut loads = Vec::new();
    let mut image_len = 0usize;
    for index in 0..phnum {
        let header = program_header_offset(phoff, phentsize, index, bytes.len(), label)?;
        if u32_at(&bytes, header)? != PT_LOAD {
            continue;
        }
        let file_offset = u32_at(&bytes, header + 4)? as usize;
        let physical_address = u32_at(&bytes, header + 12)? as u64;
        let file_size = u32_at(&bytes, header + 16)? as usize;
        if file_size == 0 || !fits_flash(physical_address, file_size as u64, memory) {
            continue;
        }
        let source_end = file_offset
            .checked_add(file_size)
            .context("ELF segment overflow")?;
        let source = bytes
            .get(file_offset..source_end)
            .with_context(|| format!("{label} ELF LOAD {index} data is truncated"))?;
        let destination = usize::try_from(physical_address - memory.flash_base)
            .context("ELF flash image offset exceeds host limits")?;
        image_len = image_len.max(
            destination
                .checked_add(file_size)
                .context("ELF flash image overflow")?,
        );
        loads.push((destination, source));
    }
    ensure!(
        !loads.is_empty(),
        "{label} ELF has no initialized flash LOAD segments"
    );
    let mut image = vec![0xff; image_len];
    for (destination, source) in loads {
        image[destination..destination + source.len()].copy_from_slice(source);
    }
    Ok(image)
}

/// Keep the factory bootloader/header/metadata intact while checking that the
/// application and its initialized RAM bytes match the ELF used for probes.
pub fn validated_factory_image(
    factory: &Path,
    elf: &Path,
    memory: &MemoryLayout,
    vector_table: u32,
    label: &str,
) -> Result<Vec<u8>> {
    let image = fs::read(factory).with_context(|| format!("reading {label} factory image"))?;
    ensure!(
        image.len() >= 8 && image.len() as u64 <= memory.flash_size,
        "{label} factory image has an invalid physical flash size"
    );
    let bytes = fs::read(elf)?;
    let phoff = u32_at(&bytes, 28)? as usize;
    let phentsize = u16_at(&bytes, 42)? as usize;
    let phnum = u16_at(&bytes, 44)? as usize;
    let mut compared = 0usize;
    for index in 0..phnum {
        let header = program_header_offset(phoff, phentsize, index, bytes.len(), label)?;
        if u32_at(&bytes, header)? != PT_LOAD {
            continue;
        }
        let source = u32_at(&bytes, header + 4)? as usize;
        let address = u32_at(&bytes, header + 12)? as u64;
        let size = u32_at(&bytes, header + 16)? as usize;
        if size == 0 || !fits_flash(address, size as u64, memory) {
            continue;
        }
        let skip = (vector_table as u64)
            .saturating_sub(address)
            .min(size as u64) as usize;
        if skip == size {
            continue;
        }
        let offset = (address - memory.flash_base) as usize + skip;
        let expected = bytes
            .get(source + skip..source + size)
            .context("application ELF LOAD is truncated")?;
        let actual = image
            .get(offset..offset + expected.len())
            .context("factory image is missing application LOAD bytes")?;
        ensure!(
            actual == expected,
            "{label} factory application differs from ELF LOAD {index}"
        );
        compared += expected.len();
    }
    ensure!(
        compared > 0,
        "{label} factory has no matching application LOAD bytes"
    );
    Ok(image)
}

/// Physical flash after a DfuSe factory flash: `retained` (or a blank part)
/// with every erase page the factory image touches erased and reprogrammed.
pub fn dfu_factory_flash(
    factory: &[u8],
    retained: Option<&[u8]>,
    memory: &MemoryLayout,
    label: &str,
) -> Result<Vec<u8>> {
    let size = usize::try_from(memory.flash_size).context("flash size")?;
    let page = usize::try_from(memory.erase_size).context("erase size")?;
    ensure!(
        page > 0 && size % page == 0,
        "{label} flash size is not a whole number of erase pages"
    );
    ensure!(
        factory.len() <= size,
        "{label} factory image is larger than physical flash"
    );
    let mut flash = match retained {
        Some(image) => {
            ensure!(
                image.len() == size,
                "{label} retained flash image must be exactly {size} bytes"
            );
            image.to_vec()
        }
        None => vec![0xff; size],
    };
    let erased = factory.len().div_ceil(page) * page;
    flash[..erased].fill(0xff);
    flash[..factory.len()].copy_from_slice(factory);
    Ok(flash)
}

/// The physical flash a node starts from: the factory image on a blank part,
/// or the DFU factory flash state when the layout asks for it.
pub fn node_flash_image(
    factory: Vec<u8>,
    layout: &crate::layout::BoardLayout,
    root: &Path,
    label: &str,
) -> Result<Vec<u8>> {
    let Some(dfu) = &layout.dfu_factory_flash else {
        return Ok(factory);
    };
    let retained = dfu
        .retained_image
        .as_ref()
        .map(|path| {
            fs::read(root.join(path))
                .with_context(|| format!("reading {label} retained flash {}", path.display()))
        })
        .transpose()?;
    dfu_factory_flash(&factory, retained.as_deref(), &layout.memory, label)
}

/// Monitor commands that hand the firmware the loader's flash status.
pub fn dfu_handoff_script(layout: &crate::layout::BoardLayout) -> String {
    match &layout.dfu_factory_flash {
        Some(dfu) if dfu.handoff_flash_status != 0 => format!(
            "physicalFlash InheritStatus 0x{:08x}\n",
            dfu.handoff_flash_status
        ),
        _ => String::new(),
    }
}

fn program_header_offset(
    phoff: usize,
    phentsize: usize,
    index: usize,
    file_len: usize,
    label: &str,
) -> Result<usize> {
    let header = phoff
        .checked_add(
            index
                .checked_mul(phentsize)
                .context("ELF program header overflow")?,
        )
        .context("ELF program header overflow")?;
    ensure!(
        header
            .checked_add(ELF32_PROGRAM_HEADER_SIZE)
            .is_some_and(|end| end <= file_len),
        "{label} ELF program header is truncated"
    );
    Ok(header)
}

fn fits_physical(base: u64, size: u64, memory: &MemoryLayout) -> bool {
    fits_flash(base, size, memory) || fits_ram_coverage(base, size, memory)
}

// ELF program headers may span adjacent physical RAM banks even when each
// allocated section stays within its own bank. Check complete coverage without
// merging or modifying the bank mappings, and never bridge flash with RAM.
fn fits_ram_coverage(base: u64, size: u64, memory: &MemoryLayout) -> bool {
    let Some(end) = base.checked_add(size) else {
        return false;
    };
    if memory
        .ram_regions
        .iter()
        .any(|region| region.base.checked_add(region.size).is_none())
    {
        return false;
    }
    if size == 0 {
        return memory.ram_regions.iter().any(|region| {
            region.size > 0 && base >= region.base && base <= region.base + region.size
        });
    }
    let mut covered = base;
    loop {
        // Extending to the furthest covering bank makes order irrelevant and
        // handles overlap without allocating/sorting or accepting a gap.
        let next = memory
            .ram_regions
            .iter()
            .filter_map(|region| {
                let region_end = region.base.checked_add(region.size)?;
                (region.base <= covered && covered < region_end).then_some(region_end)
            })
            .max();
        match next {
            Some(next) if next >= end => return true,
            Some(next) => covered = next,
            None => return false,
        }
    }
}

fn fits_flash(base: u64, size: u64, memory: &MemoryLayout) -> bool {
    fits(base, size, memory.flash_base, memory.flash_size)
}

fn fits(base: u64, size: u64, region_base: u64, region_size: u64) -> bool {
    if size == 0 {
        return base >= region_base && base <= region_base.saturating_add(region_size);
    }
    match (base.checked_add(size), region_base.checked_add(region_size)) {
        (Some(end), Some(region_end)) => base >= region_base && end <= region_end,
        _ => false,
    }
}

/// Recorded for a name that has symbols of different sizes.
pub const AMBIGUOUS_SYMBOL_SIZE: u32 = u32::MAX;

/// Sizes of the named data and object symbols in a 32-bit ELF symbol table.
/// Memory probes use them to read a static at its own width.
pub fn symbol_sizes(path: &Path) -> Result<std::collections::HashMap<String, u32>> {
    let bytes = fs::read(path).with_context(|| format!("reading ELF {}", path.display()))?;
    symbol_sizes_from(&bytes)
}

fn symbol_sizes_from(bytes: &[u8]) -> Result<std::collections::HashMap<String, u32>> {
    const SHT_SYMTAB: u32 = 2;
    const SECTION_HEADER_SIZE: usize = 40;
    const SYMBOL_SIZE: usize = 16;
    ensure!(
        bytes.len() >= ELF32_HEADER_SIZE && &bytes[0..4] == b"\x7fELF" && bytes[4] == 1,
        "not a 32-bit ELF"
    );
    let shoff = u32_at(bytes, 32)? as usize;
    let shentsize = u16_at(bytes, 46)? as usize;
    let shnum = u16_at(bytes, 48)? as usize;
    let mut sizes = std::collections::HashMap::new();
    if shoff == 0 || shnum == 0 {
        return Ok(sizes);
    }
    ensure!(
        shentsize >= SECTION_HEADER_SIZE,
        "ELF section header is too small"
    );
    let section = |index: usize| -> Result<usize> {
        index
            .checked_mul(shentsize)
            .and_then(|n| n.checked_add(shoff))
            .filter(|n| {
                n.checked_add(SECTION_HEADER_SIZE)
                    .is_some_and(|end| end <= bytes.len())
            })
            .context("ELF section header is truncated")
    };
    for index in 0..shnum {
        let header = section(index)?;
        if u32_at(bytes, header + 4)? != SHT_SYMTAB {
            continue;
        }
        let offset = u32_at(bytes, header + 16)? as usize;
        let size = u32_at(bytes, header + 20)? as usize;
        let strings = section(u32_at(bytes, header + 24)? as usize)?;
        let string_offset = u32_at(bytes, strings + 16)? as usize;
        let string_size = u32_at(bytes, strings + 20)? as usize;
        let names = string_offset
            .checked_add(string_size)
            .and_then(|end| bytes.get(string_offset..end))
            .context("ELF string table is truncated")?;
        let table = offset
            .checked_add(size)
            .and_then(|end| bytes.get(offset..end))
            .context("ELF symbol table is truncated")?;
        for symbol in table.as_chunks::<SYMBOL_SIZE>().0 {
            let name = u32_at(symbol, 0)? as usize;
            let Some(rest) = names.get(name..) else {
                continue;
            };
            let name = &rest[..rest.iter().position(|b| *b == 0).unwrap_or(rest.len())];
            if name.is_empty() {
                continue;
            }
            let Ok(name) = std::str::from_utf8(name) else {
                continue;
            };
            // Same-named statics of different sizes have no single width.
            let size = u32_at(symbol, 8)?;
            sizes
                .entry(name.to_string())
                .and_modify(|known| {
                    if *known != size {
                        *known = AMBIGUOUS_SYMBOL_SIZE;
                    }
                })
                .or_insert(size);
        }
    }
    Ok(sizes)
}

fn u16_at(bytes: &[u8], offset: usize) -> Result<u16> {
    let end = offset.checked_add(2).context("ELF field offset overflow")?;
    let value = bytes.get(offset..end).context("truncated ELF field")?;
    Ok(u16::from_le_bytes([value[0], value[1]]))
}

fn u32_at(bytes: &[u8], offset: usize) -> Result<u32> {
    let end = offset.checked_add(4).context("ELF field offset overflow")?;
    let value = bytes.get(offset..end).context("truncated ELF field")?;
    Ok(u32::from_le_bytes([value[0], value[1], value[2], value[3]]))
}

/// A minimal 32-bit ELF holding only a symbol table, for probe tests.
#[cfg(test)]
pub(crate) fn test_elf_with_symbols(symbols: &[(&str, u32, u32)]) -> Vec<u8> {
    let mut strings = vec![0u8];
    let mut table = vec![0u8; 16];
    for (name, value, size) in symbols {
        let name_offset = strings.len() as u32;
        strings.extend_from_slice(name.as_bytes());
        strings.push(0);
        table.extend_from_slice(&name_offset.to_le_bytes());
        table.extend_from_slice(&value.to_le_bytes());
        table.extend_from_slice(&size.to_le_bytes());
        table.extend_from_slice(&[0x11, 0, 1, 0]); // global object, section 1
    }
    let table_offset = ELF32_HEADER_SIZE;
    let strings_offset = table_offset + table.len();
    let headers_offset = strings_offset + strings.len();
    let mut elf = vec![0u8; ELF32_HEADER_SIZE];
    elf[0..4].copy_from_slice(b"\x7fELF");
    elf[4] = 1;
    elf[5] = 1;
    elf[32..36].copy_from_slice(&(headers_offset as u32).to_le_bytes());
    elf[46..48].copy_from_slice(&40u16.to_le_bytes());
    elf[48..50].copy_from_slice(&3u16.to_le_bytes());
    elf.extend_from_slice(&table);
    elf.extend_from_slice(&strings);
    let mut header = |kind: u32, offset: usize, size: usize, link: u32| {
        let mut h = [0u8; 40];
        h[4..8].copy_from_slice(&kind.to_le_bytes());
        h[16..20].copy_from_slice(&(offset as u32).to_le_bytes());
        h[20..24].copy_from_slice(&(size as u32).to_le_bytes());
        h[24..28].copy_from_slice(&link.to_le_bytes());
        elf.extend_from_slice(&h);
    };
    header(0, 0, 0, 0);
    header(2, table_offset, table.len(), 2);
    header(3, strings_offset, strings.len(), 0);
    elf
}

#[cfg(test)]
mod tests {
    use super::{
        flash_image, reset_vector, symbol_sizes_from, test_elf_with_symbols, validate_elf,
        validated_factory_image, AMBIGUOUS_SYMBOL_SIZE,
    };
    use crate::layout::{MemoryLayout, MemoryRegion};
    use std::{fs, path::Path};

    #[test]
    fn factory_validation_preserves_header_and_rejects_stale_application() {
        let temp = tempfile::tempdir().unwrap();
        let elf_path = temp.path().join("app.elf");
        let factory_path = temp.path().join("factory.bin");
        let mut app = elf(0x0800_4000, 0x0800_4000, 0x208, 0x208);
        app[84 + 0x200..].copy_from_slice(&[1, 2, 3, 4, 5, 6, 7, 8]);
        write(&elf_path, &app);
        let mut factory = vec![0xa5; 0x4208];
        factory[0x4200..].copy_from_slice(&[1, 2, 3, 4, 5, 6, 7, 8]);
        write(&factory_path, &factory);
        assert_eq!(
            validated_factory_image(&factory_path, &elf_path, &memory(), 0x0800_4200, "test")
                .unwrap(),
            factory
        );
        factory[0x4204] ^= 1;
        write(&factory_path, &factory);
        assert!(
            validated_factory_image(&factory_path, &elf_path, &memory(), 0x0800_4200, "test")
                .is_err()
        );
        write(&factory_path, &factory[..0x4204]);
        assert!(
            validated_factory_image(&factory_path, &elf_path, &memory(), 0x0800_4200, "test")
                .is_err()
        );
    }

    fn memory() -> MemoryLayout {
        MemoryLayout {
            flash_base: 0x0800_0000,
            flash_size: 0x80000,
            ram_regions: vec![MemoryRegion {
                name: "sram".into(),
                base: 0x2000_0000,
                size: 0x1c000,
            }],
            bootloader_size: 0x4000,
            slot_a_base: 0x0800_4000,
            slot_a_size: 0x74000,
            slot_b_base: None,
            slot_b_size: None,
            delta_base: None,
            delta_size: None,
            persistent_data_base: None,
            persistent_data_size: None,
            erase_size: 0x800,
            write_alignment: 8,
            sedsnet_pool: 4096,
        }
    }

    fn elf(load_vaddr: u32, load_paddr: u32, filesz: u32, memsz: u32) -> Vec<u8> {
        let mut data = vec![0_u8; 52 + 32 + filesz as usize];
        data[0..6].copy_from_slice(b"\x7fELF\x01\x01");
        data[24..28].copy_from_slice(&0x0800_4001_u32.to_le_bytes());
        data[28..32].copy_from_slice(&52_u32.to_le_bytes());
        data[42..44].copy_from_slice(&32_u16.to_le_bytes());
        data[44..46].copy_from_slice(&1_u16.to_le_bytes());
        data[52..56].copy_from_slice(&1_u32.to_le_bytes());
        data[56..60].copy_from_slice(&84_u32.to_le_bytes());
        data[60..64].copy_from_slice(&load_vaddr.to_le_bytes());
        data[64..68].copy_from_slice(&load_paddr.to_le_bytes());
        data[68..72].copy_from_slice(&filesz.to_le_bytes());
        data[72..76].copy_from_slice(&memsz.to_le_bytes());
        data
    }

    fn write(path: &Path, bytes: &[u8]) {
        fs::write(path, bytes).unwrap();
    }

    #[test]
    fn accepts_segment_at_exact_ram_limit() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ok.elf");
        write(&path, &elf(0x2000_0000, 0x0800_5000, 4, 0x1c000));
        validate_elf(&path, &memory(), "firmware").unwrap();
    }

    fn split_fc_ram() -> MemoryLayout {
        let mut layout = memory();
        layout.ram_regions = vec![
            MemoryRegion {
                name: "sram".into(),
                base: 0x2000_0000,
                size: 0x33000,
            },
            MemoryRegion {
                name: "dma_sram".into(),
                base: 0x2003_3000,
                size: 0x11000,
            },
        ];
        layout
    }

    #[test]
    fn accepts_segment_spanning_adjacent_ram_regions() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("adjacent.elf");
        write(&path, &elf(0x2003_2000, 0x0800_5000, 4, 0x2000));
        validate_elf(&path, &split_fc_ram(), "adjacent RAM").unwrap();
    }

    #[test]
    fn accepts_current_fc_nobits_span_in_either_bank_order() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("fc-nobits.elf");
        // Actual d199 Observer_ON LOAD2 values; no initialized bytes.
        write(&path, &elf(0x2000_0160, 0x0807_3100, 0, 0x3c670));
        let mut layout = split_fc_ram();
        let before: Vec<_> = layout
            .ram_regions
            .iter()
            .map(|r| (r.name.clone(), r.base, r.size))
            .collect();
        validate_elf(&path, &layout, "current FC NOBITS").unwrap();
        assert_eq!(
            layout
                .ram_regions
                .iter()
                .map(|r| (r.name.clone(), r.base, r.size))
                .collect::<Vec<_>>(),
            before
        );
        layout.ram_regions.reverse();
        validate_elf(&path, &layout, "reversed RAM banks").unwrap();
    }

    #[test]
    fn rejects_ram_union_with_one_byte_gap() {
        let mut layout = split_fc_ram();
        layout.ram_regions[1].base += 1;
        layout.ram_regions[1].size -= 1;
        assert!(!super::fits_physical(0x2003_2fff, 2, &layout));
    }

    #[test]
    fn rejects_ram_union_outer_bounds() {
        let layout = split_fc_ram();
        assert!(!super::fits_physical(0x1fff_ffff, 2, &layout));
        assert!(!super::fits_physical(0x2000_0000, 0x44001, &layout));
        assert!(super::fits_physical(0x2000_0000, 0x44000, &layout));
    }

    #[test]
    fn rejects_ram_union_arithmetic_overflow() {
        let layout = split_fc_ram();
        assert!(!super::fits_physical(u64::MAX - 1, 4, &layout));
        let mut overflowing = layout;
        overflowing.ram_regions.push(MemoryRegion {
            name: "invalid".into(),
            base: u64::MAX - 1,
            size: 4,
        });
        assert!(!super::fits_physical(0x2000_0000, 1, &overflowing));
        assert!(!super::fits_physical(u64::MAX, 0, &overflowing));
    }

    #[test]
    fn does_not_join_flash_to_adjacent_ram() {
        let mut layout = memory();
        layout.ram_regions[0].base = layout.flash_base + layout.flash_size;
        assert!(!super::fits_physical(
            layout.ram_regions[0].base - 1,
            2,
            &layout
        ));
    }

    #[test]
    fn zero_file_size_load_does_not_overwrite_initialized_flash() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("overlapping-nobits.elf");
        let mut data = elf(0x0800_4000, 0x0800_4000, 8, 8);
        let payload = vec![1, 2, 3, 4, 5, 6, 7, 8];
        data.truncate(84);
        data.resize(116, 0);
        data.extend_from_slice(&payload);
        data[44..46].copy_from_slice(&2_u16.to_le_bytes());
        data[56..60].copy_from_slice(&116_u32.to_le_bytes());
        data[84..88].copy_from_slice(&1_u32.to_le_bytes());
        data[92..96].copy_from_slice(&0x2000_0160_u32.to_le_bytes());
        data[96..100].copy_from_slice(&0x0800_4004_u32.to_le_bytes());
        data[104..108].copy_from_slice(&0x3c670_u32.to_le_bytes());
        write(&path, &data);
        let image = flash_image(&path, &split_fc_ram(), "NOBITS overlap").unwrap();
        assert_eq!(&image[0x4000..], payload);
        assert!(image[..0x4000].iter().all(|byte| *byte == 0xff));
    }

    #[test]
    fn rejects_segment_one_byte_beyond_ram() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("oom.elf");
        write(&path, &elf(0x2000_0000, 0x0800_5000, 4, 0x1c001));
        let error = validate_elf(&path, &memory(), "firmware")
            .unwrap_err()
            .to_string();
        assert!(error.contains("exceeds every physical flash/RAM region"));
    }

    #[test]
    fn rejects_segment_one_byte_beyond_flash() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("oversize.elf");
        write(&path, &elf(0x0800_0000, 0x0800_0000, 0x80001, 0x80001));
        let error = validate_elf(&path, &memory(), "firmware")
            .unwrap_err()
            .to_string();
        assert!(error.contains("exceeds every physical flash/RAM region"));
    }

    #[test]
    fn finds_a_relocated_vector_table_inside_an_elf_segment() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("vectors.elf");
        let mut data = elf(0x0800_4000, 0x0800_4000, 0x300, 0x300);
        data[24..28].copy_from_slice(&0x0800_5101_u32.to_le_bytes());
        data[0x200..0x204].copy_from_slice(&0x2001_c000_u32.to_le_bytes());
        data[0x204..0x208].copy_from_slice(&0x0800_5101_u32.to_le_bytes());
        write(&path, &data);
        assert_eq!(
            reset_vector(&path, &memory(), "firmware").unwrap(),
            (0x2001_c000, 0x0800_5101, 0x0800_41ac)
        );
    }

    #[test]
    fn builds_erased_sparse_flash_image_from_physical_load_addresses() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("flash.elf");
        let mut data = elf(0x2000_0000, 0x0800_5000, 4, 8);
        data[84..88].copy_from_slice(&[1, 2, 3, 4]);
        write(&path, &data);
        let image = flash_image(&path, &memory(), "firmware").unwrap();
        assert_eq!(&image[0x5000..0x5004], &[1, 2, 3, 4]);
        assert!(image[..0x5000].iter().all(|byte| *byte == 0xff));
    }

    #[test]
    fn dfu_factory_flash_rewrites_only_the_pages_the_image_covers() {
        let memory = crate::layout::MemoryLayout {
            flash_base: 0x0800_0000,
            flash_size: 0x2000,
            ram_regions: vec![],
            bootloader_size: 0x800,
            slot_a_base: 0x0800_0800,
            slot_a_size: 0x800,
            slot_b_base: None,
            slot_b_size: None,
            delta_base: None,
            delta_size: None,
            persistent_data_base: Some(0x0800_1800),
            persistent_data_size: Some(0x800),
            erase_size: 0x800,
            write_alignment: 8,
            sedsnet_pool: 0,
        };
        let retained = vec![0x5a; 0x2000];
        let factory = vec![0x11; 0x900];
        let flash = super::dfu_factory_flash(&factory, Some(&retained), &memory, "t").unwrap();
        assert!(flash[..0x900].iter().all(|&b| b == 0x11));
        assert!(flash[0x900..0x1000].iter().all(|&b| b == 0xff));
        assert!(flash[0x1000..].iter().all(|&b| b == 0x5a));
        let blank = super::dfu_factory_flash(&factory, None, &memory, "t").unwrap();
        assert!(blank[0x900..].iter().all(|&b| b == 0xff));
        assert!(super::dfu_factory_flash(&factory, Some(&retained[..16]), &memory, "t").is_err());
    }

    #[test]
    fn symbol_sizes_come_from_the_symbol_table() {
        let elf = test_elf_with_symbols(&[
            ("floor_state", 0x2000_0013, 1),
            ("g_counter", 0x2000_0014, 4),
            ("dup", 0x2000_0020, 1),
            ("dup", 0x2000_0030, 2),
        ]);
        let sizes = symbol_sizes_from(&elf).unwrap();
        assert_eq!(sizes["floor_state"], 1);
        assert_eq!(sizes["g_counter"], 4);
        assert_eq!(sizes["dup"], AMBIGUOUS_SYMBOL_SIZE);
        assert!(symbol_sizes_from(&elf[..40]).is_err());
    }
}
