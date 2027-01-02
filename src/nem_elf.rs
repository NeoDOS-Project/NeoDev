//! Minimal ELF64 little-endian relocatable (`ET_REL`) reader for the NEM packer.
//!
//! Extracts concatenated `.text`/`.rodata`/`.data`/`.bss` payloads (respecting
//! `sh_addralign`), symbol table entries mapped to their concatenated section,
//! and `SHT_RELA` relocations targeting `.text`, `.rodata` or `.data`.

use anyhow::{anyhow, bail, Context, Result};
use std::collections::HashMap;

const ELFCLASS64: u8 = 2;
const ELFDATA2LSB: u8 = 1;
pub(crate) const ET_REL: u16 = 1;

pub(crate) const SHT_PROGBITS: u32 = 1;
pub(crate) const SHT_SYMTAB: u32 = 2;
pub(crate) const SHT_RELA: u32 = 4;
pub(crate) const SHT_NOBITS: u32 = 8;

pub(crate) const SHF_WRITE: u64 = 0x01;
pub(crate) const SHF_ALLOC: u64 = 0x02;
pub(crate) const SHF_EXECINSTR: u64 = 0x04;

const SECT_TEXT: u16 = 0;
const SECT_RODATA: u16 = 1;
const SECT_DATA: u16 = 2;
const SECT_BSS: u16 = 3;

const NEM_SECT_UNDEF: u16 = 0xFFFF;

struct Section {
    name: String,
    s_type: u32,
    flags: u64,
    size: usize,
    link: usize,
    info: usize,
    addralign: u64,
    data: Vec<u8>,
}

pub(crate) struct ElfSymbol {
    pub(crate) name: String,
    pub(crate) st_type: u8,
    pub(crate) shndx: u16,
    pub(crate) value: u64,
    pub(crate) nem_section: u16,
}

pub(crate) struct ElfReloc {
    pub(crate) offset: u64,
    pub(crate) r_type: u32,
    pub(crate) sym: usize,
    pub(crate) addend: i64,
    pub(crate) section: u16,
}

pub(crate) struct ParsedElf {
    pub(crate) text: Vec<u8>,
    pub(crate) rodata: Vec<u8>,
    pub(crate) data: Vec<u8>,
    pub(crate) bss_size: usize,
    pub(crate) symbols: Vec<ElfSymbol>,
    pub(crate) relocs: Vec<ElfReloc>,
}

fn read_u16(buf: &[u8], off: usize) -> Result<u16> {
    let end = off.checked_add(2).context("offset overflow")?;
    let s = buf
        .get(off..end)
        .ok_or_else(|| anyhow!("truncated ELF: cannot read u16 at {off}"))?;
    Ok(u16::from_le_bytes([s[0], s[1]]))
}

fn read_u32(buf: &[u8], off: usize) -> Result<u32> {
    let end = off.checked_add(4).context("offset overflow")?;
    let s = buf
        .get(off..end)
        .ok_or_else(|| anyhow!("truncated ELF: cannot read u32 at {off}"))?;
    Ok(u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
}

fn read_u64(buf: &[u8], off: usize) -> Result<u64> {
    let end = off.checked_add(8).context("offset overflow")?;
    let s = buf
        .get(off..end)
        .ok_or_else(|| anyhow!("truncated ELF: cannot read u64 at {off}"))?;
    Ok(u64::from_le_bytes([
        s[0], s[1], s[2], s[3], s[4], s[5], s[6], s[7],
    ]))
}

/// Slice `data[off..off+size]`, clamping to `data.len()` like Python slicing.
fn slice_clamped(data: &[u8], off: u64, size: u64) -> &[u8] {
    let start = usize::try_from(off).unwrap_or(usize::MAX).min(data.len());
    let end = start
        .saturating_add(usize::try_from(size).unwrap_or(usize::MAX))
        .min(data.len());
    &data[start..end]
}

fn read_cstr_ascii(tab: &[u8], idx: usize) -> Result<String> {
    let rest = tab
        .get(idx..)
        .ok_or_else(|| anyhow!("string table offset {idx} out of bounds"))?;
    let end = rest
        .iter()
        .position(|b| *b == 0)
        .ok_or_else(|| anyhow!("unterminated string at offset {idx} in string table"))?;
    let bytes: Vec<u8> = rest[..end]
        .iter()
        .map(|b| if b.is_ascii() { *b } else { b'?' })
        .collect();
    Ok(String::from_utf8(bytes).expect("ASCII-only buffer"))
}

pub(crate) fn align_up(value: usize, align: usize) -> usize {
    let align = align.max(1);
    value.wrapping_add(align - 1) & !(align - 1)
}

fn concat_sections(secs: &[usize], sections: &[Section]) -> (Vec<u8>, HashMap<String, usize>) {
    let mut out = Vec::new();
    let mut offsets = HashMap::new();
    for &idx in secs {
        let s = &sections[idx];
        let align = usize::try_from(s.addralign).unwrap_or(1).max(1);
        out.resize(align_up(out.len(), align), 0);
        offsets.insert(s.name.clone(), out.len());
        out.extend_from_slice(&s.data);
    }
    (out, offsets)
}

fn section_category_offset(
    shndx: usize,
    value: u64,
    sections: &[Section],
    text_off: &HashMap<String, usize>,
    rodata_off: &HashMap<String, usize>,
    data_off: &HashMap<String, usize>,
    bss_off: &HashMap<String, usize>,
) -> (Option<u64>, u16) {
    let Some(sec) = sections.get(shndx) else {
        return (None, NEM_SECT_UNDEF);
    };
    let name = &sec.name;
    if let Some(base) = text_off.get(name) {
        return (Some((*base as u64).wrapping_add(value)), SECT_TEXT);
    }
    if let Some(base) = rodata_off.get(name) {
        return (Some((*base as u64).wrapping_add(value)), SECT_RODATA);
    }
    if let Some(base) = data_off.get(name) {
        return (Some((*base as u64).wrapping_add(value)), SECT_DATA);
    }
    if let Some(base) = bss_off.get(name) {
        return (Some((*base as u64).wrapping_add(value)), SECT_BSS);
    }
    (None, NEM_SECT_UNDEF)
}

pub(crate) fn parse_elf(data: &[u8]) -> Result<ParsedElf> {
    if data.len() < 64 || &data[0..4] != b"\x7fELF" {
        bail!("not a valid ELF file");
    }
    if data[4] != ELFCLASS64 {
        bail!("only 64-bit ELF supported, got class {}", data[4]);
    }
    if data[5] != ELFDATA2LSB {
        bail!("only little-endian ELF supported");
    }
    let e_type = read_u16(data, 16)?;
    if e_type != ET_REL {
        bail!("expected relocatable .o file (ET_REL), got ELF type {e_type}");
    }

    let e_shoff = read_u64(data, 40)?;
    let e_shentsize = usize::from(read_u16(data, 58)?);
    let e_shnum = usize::from(read_u16(data, 60)?);
    let e_shstrndx = usize::from(read_u16(data, 62)?);
    if e_shoff == 0 || e_shnum == 0 || e_shentsize < 64 {
        bail!("ELF has no valid section header table");
    }

    let mut raw_secs = Vec::with_capacity(e_shnum);
    for i in 0..e_shnum {
        let idx_off = i
            .checked_mul(e_shentsize)
            .and_then(|v| usize::try_from(e_shoff).ok()?.checked_add(v))
            .context("section header offset overflow")?;
        let name_idx = usize::try_from(read_u32(data, idx_off)?).unwrap_or(usize::MAX);
        let s_type = read_u32(data, idx_off + 4)?;
        let flags = read_u64(data, idx_off + 8)?;
        let offset = read_u64(data, idx_off + 24)?;
        let size = read_u64(data, idx_off + 32)?;
        let link = usize::try_from(read_u32(data, idx_off + 40)?).unwrap_or(usize::MAX);
        let info = usize::try_from(read_u32(data, idx_off + 44)?).unwrap_or(usize::MAX);
        let addralign = read_u64(data, idx_off + 48)?;
        raw_secs.push((name_idx, s_type, flags, offset, size, link, info, addralign));
    }

    let shstr_sec = raw_secs
        .get(e_shstrndx)
        .ok_or_else(|| anyhow!("e_shstrndx {e_shstrndx} out of range"))?;
    let shstr_off = usize::try_from(shstr_sec.3).unwrap_or(usize::MAX).min(data.len());
    let shstrtab = &data[shstr_off..];

    let mut sections = Vec::with_capacity(e_shnum);
    for (name_idx, s_type, flags, offset, size, link, info, addralign) in raw_secs {
        let name = read_cstr_ascii(shstrtab, name_idx)?;
        let sec_data = if s_type == SHT_NOBITS {
            Vec::new()
        } else {
            slice_clamped(data, offset, size).to_vec()
        };
        sections.push(Section {
            name,
            s_type,
            flags,
            size: usize::try_from(size).unwrap_or(usize::MAX),
            link,
            info,
            addralign,
            data: sec_data,
        });
    }

    let mut text_idx = Vec::new();
    let mut rodata_idx = Vec::new();
    let mut data_idx = Vec::new();
    let mut bss_idx = Vec::new();
    let mut symtab_idx = None;

    for (i, s) in sections.iter().enumerate() {
        if s.s_type == SHT_PROGBITS && s.flags & SHF_EXECINSTR != 0 {
            text_idx.push(i);
        } else if s.s_type == SHT_PROGBITS
            && s.flags & SHF_ALLOC != 0
            && s.flags & (SHF_EXECINSTR | SHF_WRITE) == 0
        {
            rodata_idx.push(i);
        } else if s.s_type == SHT_PROGBITS && s.flags & SHF_ALLOC != 0 && s.flags & SHF_WRITE != 0 {
            data_idx.push(i);
        } else if s.s_type == SHT_NOBITS && s.flags & SHF_ALLOC != 0 && s.flags & SHF_WRITE != 0 {
            bss_idx.push(i);
        } else if s.s_type == SHT_SYMTAB {
            symtab_idx = Some(i);
        }
    }

    let (text_data, text_off) = concat_sections(&text_idx, &sections);
    let (rodata_data, rodata_off) = concat_sections(&rodata_idx, &sections);
    let (data_data, data_off) = concat_sections(&data_idx, &sections);

    let mut bss_size = 0usize;
    let mut bss_off = HashMap::new();
    for &idx in &bss_idx {
        let s = &sections[idx];
        let align = usize::try_from(s.addralign).unwrap_or(1).max(1);
        bss_size = align_up(bss_size, align);
        bss_off.insert(s.name.clone(), bss_size);
        bss_size = bss_size.wrapping_add(s.size);
    }

    let mut symbols = Vec::new();
    if let Some(si) = symtab_idx {
        let sym_sec = &sections[si];
        let str_sec = sections
            .get(sym_sec.link)
            .ok_or_else(|| anyhow!("symtab link {} out of range", sym_sec.link))?;
        let count = sym_sec.data.len() / 24;
        for i in 0..count {
            let off = i * 24;
            let st_name = usize::try_from(read_u32(&sym_sec.data, off)?).unwrap_or(usize::MAX);
            let st_info = sym_sec.data[off + 4];
            let st_shndx = read_u16(&sym_sec.data, off + 6)?;
            let st_value = read_u64(&sym_sec.data, off + 8)?;
            let name = if st_name == 0 {
                String::new()
            } else {
                read_cstr_ascii(&str_sec.data, st_name)?
            };
            let (adj_val, nem_sec) = section_category_offset(
                usize::from(st_shndx),
                st_value,
                &sections,
                &text_off,
                &rodata_off,
                &data_off,
                &bss_off,
            );
            symbols.push(ElfSymbol {
                name,
                st_type: st_info & 0x0F,
                shndx: st_shndx,
                value: adj_val.unwrap_or(st_value),
                nem_section: nem_sec,
            });
        }
    }

    let mut all_offsets: HashMap<String, usize> = HashMap::new();
    for (k, v) in &text_off {
        all_offsets.insert(k.clone(), *v);
    }
    for (k, v) in &rodata_off {
        all_offsets.insert(k.clone(), *v);
    }
    for (k, v) in &data_off {
        all_offsets.insert(k.clone(), *v);
    }
    all_offsets.insert(".text".to_string(), 0);

    let mut relocs = Vec::new();
    for s in &sections {
        if s.s_type != SHT_RELA || s.size == 0 {
            continue;
        }
        let tgt = sections
            .get(s.info)
            .map(|sec| sec.name.as_str())
            .unwrap_or("");
        let nem_sec = if tgt == ".text" || tgt.starts_with(".text.") {
            SECT_TEXT
        } else if tgt.starts_with(".rodata") {
            SECT_RODATA
        } else if tgt == ".data" || tgt.starts_with(".data.") {
            SECT_DATA
        } else {
            continue;
        };
        let base = all_offsets.get(tgt).copied().unwrap_or(0) as u64;
        let count = s.data.len() / 24;
        for i in 0..count {
            let off = i * 24;
            let r_offset = read_u64(&s.data, off)?;
            let r_info = read_u64(&s.data, off + 8)?;
            let r_addend = i64::from_le_bytes([
                s.data[off + 16],
                s.data[off + 17],
                s.data[off + 18],
                s.data[off + 19],
                s.data[off + 20],
                s.data[off + 21],
                s.data[off + 22],
                s.data[off + 23],
            ]);
            relocs.push(ElfReloc {
                offset: base.wrapping_add(r_offset),
                r_type: (r_info & 0xFFFF_FFFF) as u32,
                sym: usize::try_from(r_info >> 32).unwrap_or(usize::MAX),
                addend: r_addend,
                section: nem_sec,
            });
        }
    }

    Ok(ParsedElf {
        text: text_data,
        rodata: rodata_data,
        data: data_data,
        bss_size,
        symbols,
        relocs,
    })
}

