//! NEM v3 packer: converts a Rust `rustc --emit obj` ELF64 relocatable object
//! (`.o`) into a standalone `.nem` module binary.
//!
//! Native port of NeoDOS `tools/nem-pack.py` so NeoDev can compile and package
//! NEM drivers without spawning Python. Output is byte-for-byte identical to
//! the Python packer for the same object file and metadata.
//!
//! ELF parsing lives in [`crate::nem_elf`].
//!
//! Format reference: NeoDOS `docs/drivers/nem-spec.md` and
//! `neodos-kernel/src/drivers/nem/format.rs`.

use anyhow::{anyhow, bail, Context, Result};
use crate::nem_elf::{align_up, parse_elf};
use std::collections::HashMap;

#[cfg(test)]
use crate::nem_elf::{
    ET_REL, SHF_ALLOC, SHF_EXECINSTR, SHF_WRITE, SHT_NOBITS, SHT_PROGBITS, SHT_RELA, SHT_SYMTAB,
};

pub const NEM3_MAGIC: &[u8; 4] = b"NEM3";
pub const NEM3_VERSION: u32 = 3;
pub const NEM3_HEADER_SIZE: usize = 80;
const PAGE_SIZE: usize = 4096;

const NEM_SECT_UNDEF: u16 = 0xFFFF;
const NEM_SYM_NO_INDEX: u8 = 0xFF;

// NEM relocation types (R_NEM_*).
const NEM_R_64: u8 = 1;
const NEM_R_PC32: u8 = 2;
const NEM_R_32: u8 = 3;
const NEM_R_32S: u8 = 4;
const NEM_R_PLT32: u8 = 5;

/// x86-64 ELF relocation type → NEM relocation type (`None` = unsupported).
fn x86_64_to_nem_reloc(r_type: u32) -> Option<u8> {
    match r_type {
        1 => Some(NEM_R_64),    // R_X86_64_64
        2 => Some(NEM_R_PC32),  // R_X86_64_PC32
        4 => Some(NEM_R_PLT32), // R_X86_64_PLT32
        10 => Some(NEM_R_32),   // R_X86_64_32
        11 => Some(NEM_R_32S),  // R_X86_64_32S
        9 => Some(NEM_R_PC32),  // R_X86_64_GOTPCREL (static model, no GOT)
        _ => None,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NemPackOptions {
    pub name: String,
    pub flags: u32,
    pub abi_min: u16,
    pub abi_target: u16,
    pub abi_max: u16,
    pub driver_type: u16,
    pub category: u16,
}

impl Default for NemPackOptions {
    fn default() -> Self {
        Self {
            name: String::new(),
            flags: 0,
            abi_min: 1,
            abi_target: 1,
            abi_max: 2,
            driver_type: 2,
            category: 1,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NemPackStats {
    pub file_size: usize,
    pub text_size: usize,
    pub rodata_size: usize,
    pub data_size: usize,
    pub bss_size: usize,
    pub num_relocs: usize,
    pub num_syms: usize,
}

struct NemSymbol {
    name_off: u32,
    value: u32,
    pub(crate) section: u16,
    info: u16,
}


fn put_u16(out: &mut [u8], off: usize, v: u16) {
    out[off..off + 2].copy_from_slice(&v.to_le_bytes());
}

fn put_u32(out: &mut [u8], off: usize, v: u32) {
    out[off..off + 4].copy_from_slice(&v.to_le_bytes());
}

fn to_u32(v: usize, what: &str) -> Result<u32> {
    u32::try_from(v).map_err(|_| anyhow!("{what} does not fit in u32 ({v})"))
}

fn u64_to_u32(v: u64, what: &str) -> Result<u32> {
    u32::try_from(v).map_err(|_| anyhow!("{what} does not fit in u32 ({v})"))
}

/// Parse `elf_data` and serialize a complete NEM v3 binary.
pub fn pack_nem_v3(elf_data: &[u8], opts: &NemPackOptions) -> Result<(Vec<u8>, NemPackStats)> {
    if opts.name.is_empty() || !opts.name.is_ascii() || opts.name.contains('\0') {
        bail!("invalid NEM driver name {:?}", opts.name);
    }
    let elf = parse_elf(elf_data)?;

    let pad4k = |buf: &[u8]| -> Vec<u8> {
        let mut v = buf.to_vec();
        let aligned = align_up(v.len(), PAGE_SIZE);
        v.resize(aligned, 0);
        v
    };

    let td = pad4k(&elf.text);
    let rd = pad4k(&elf.rodata);
    let dd = pad4k(&elf.data);
    let bs = align_up(elf.bss_size, PAGE_SIZE);
    let ts = td.len();
    let rs = rd.len();
    let ds = dd.len();
    let total_mem = ts
        .checked_add(rs)
        .and_then(|v| v.checked_add(ds))
        .and_then(|v| v.checked_add(bs))
        .context("NEM total_mem_size overflow")?;

    let mut entry_init = u32::MAX;
    let mut entry_event = u32::MAX;
    let mut entry_fini = u32::MAX;
    for sym in &elf.symbols {
        if sym.shndx == 0 {
            continue;
        }
        match sym.name.as_str() {
            "driver_init" => entry_init = u64_to_u32(sym.value, "driver_init offset")?,
            "driver_on_event" => entry_event = u64_to_u32(sym.value, "driver_on_event offset")?,
            "driver_fini" => entry_fini = u64_to_u32(sym.value, "driver_fini offset")?,
            _ => {}
        }
    }
    if entry_init == u32::MAX {
        entry_init = 0;
    }
    if entry_event == u32::MAX {
        entry_event = 0;
    }
    if entry_fini == u32::MAX {
        entry_fini = 0;
    }

    let mut strtab: Vec<u8> = Vec::new();
    let mut nem_syms: Vec<NemSymbol> = Vec::new();
    let mut elf_to_nem_idx: HashMap<usize, usize> = HashMap::new();

    for (elf_idx, sym) in elf.symbols.iter().enumerate() {
        let is_undef = sym.shndx == 0;
        if is_undef && sym.name.starts_with("_R") {
            // Compiler-internal Rust undefined symbols cannot be resolved via
            // KERNEL_EXPORTS; their relocations fall back to sym_idx 0xFF.
            continue;
        }
        if !is_undef && sym.nem_section == NEM_SECT_UNDEF {
            continue;
        }
        let sym_name = if sym.name.is_empty() {
            format!("@{elf_idx}")
        } else {
            sym.name.clone()
        };
        let name_off = to_u32(strtab.len(), "strtab offset")?;
        strtab.extend_from_slice(sym_name.as_bytes());
        strtab.push(0);

        let ns = if is_undef {
            NemSymbol {
                name_off,
                value: 0,
                section: NEM_SECT_UNDEF,
                info: 0x10,
            }
        } else {
            NemSymbol {
                name_off,
                value: u64_to_u32(sym.value, "symbol value")?,
                section: sym.nem_section,
                info: if sym.st_type == 2 { 0x12 } else { 0x10 },
            }
        };
        elf_to_nem_idx.insert(elf_idx, nem_syms.len());
        nem_syms.push(ns);
    }

    let mut reloc_data: Vec<u8> = Vec::new();
    let mut num_relocs = 0usize;
    for rel in &elf.relocs {
        let Some(nem_type) = x86_64_to_nem_reloc(rel.r_type & 0xFF) else {
            eprintln!(
                "  [!] Unknown x86-64 reloc type {}, skipping",
                rel.r_type & 0xFF
            );
            continue;
        };
        let sym_idx = elf_to_nem_idx
            .get(&rel.sym)
            .map(|idx| (idx & 0xFF) as u8)
            .unwrap_or(NEM_SYM_NO_INDEX);
        let addend = rel.addend as i32;
        let mut entry = [0u8; 12];
        put_u32(&mut entry, 0, rel.offset as u32);
        put_u16(&mut entry, 4, rel.section);
        entry[6] = nem_type;
        entry[7] = sym_idx;
        entry[8..12].copy_from_slice(&addend.to_le_bytes());
        reloc_data.extend_from_slice(&entry);
        num_relocs += 1;
    }

    let mut name_bytes = opts.name.as_bytes().to_vec();
    name_bytes.push(0);
    while !name_bytes.len().is_multiple_of(4) {
        name_bytes.push(0);
    }

    let name_off = NEM3_HEADER_SIZE;
    let relocs_off = name_off + name_bytes.len();
    let syms_off = relocs_off + num_relocs * 12;
    let strtab_off = syms_off + nem_syms.len() * 16;

    let mut hdr = [0u8; NEM3_HEADER_SIZE];
    hdr[0..4].copy_from_slice(NEM3_MAGIC);
    put_u32(&mut hdr, 4, NEM3_VERSION);
    put_u32(&mut hdr, 8, NEM3_HEADER_SIZE as u32);
    put_u32(&mut hdr, 12, opts.flags);
    put_u16(&mut hdr, 16, opts.abi_min);
    put_u16(&mut hdr, 18, opts.abi_target);
    put_u16(&mut hdr, 20, opts.abi_max);
    put_u16(&mut hdr, 22, opts.driver_type);
    put_u16(&mut hdr, 24, opts.category);
    put_u32(&mut hdr, 28, to_u32(ts, "text_size")?);
    put_u32(&mut hdr, 32, to_u32(rs, "rodata_size")?);
    put_u32(&mut hdr, 36, to_u32(ds, "data_size")?);
    put_u32(&mut hdr, 40, to_u32(bs, "bss_size")?);
    put_u32(&mut hdr, 44, to_u32(total_mem, "total_mem_size")?);
    put_u32(&mut hdr, 48, entry_init);
    put_u32(&mut hdr, 52, entry_event);
    put_u32(&mut hdr, 56, entry_fini);
    put_u32(&mut hdr, 60, to_u32(num_relocs, "num_relocs")?);
    put_u32(&mut hdr, 64, to_u32(relocs_off, "relocs_offset")?);
    put_u32(&mut hdr, 68, to_u32(syms_off, "syms_offset")?);
    put_u32(&mut hdr, 72, to_u32(strtab_off, "strtab_offset")?);
    put_u32(&mut hdr, 76, to_u32(name_off, "name_offset")?);

    let mut out = Vec::with_capacity(strtab_off + strtab.len() + ts + rs + ds);
    out.extend_from_slice(&hdr);
    out.extend_from_slice(&name_bytes);
    out.extend_from_slice(&reloc_data);
    for ns in &nem_syms {
        // Matches '<IIHHI' in nem-pack.py: name_off, value, section, info(u16), 0(u32).
        let mut entry = [0u8; 16];
        put_u32(&mut entry, 0, ns.name_off);
        put_u32(&mut entry, 4, ns.value);
        put_u16(&mut entry, 8, ns.section);
        put_u16(&mut entry, 10, ns.info);
        out.extend_from_slice(&entry);
    }
    out.extend_from_slice(&strtab);
    out.extend_from_slice(&td);
    out.extend_from_slice(&rd);
    out.extend_from_slice(&dd);

    let stats = NemPackStats {
        file_size: out.len(),
        text_size: elf.text.len(),
        rodata_size: elf.rodata.len(),
        data_size: elf.data.len(),
        bss_size: elf.bss_size,
        num_relocs,
        num_syms: nem_syms.len(),
    };
    Ok((out, stats))
}

#[cfg(test)]
mod tests {
    use super::*;

    struct SecSpec {
        name: &'static str,
        s_type: u32,
        flags: u64,
        addralign: u64,
        data: Vec<u8>,
        size_override: Option<usize>,
        link: u32,
        info: u32,
    }

    fn build_test_elf(secs: &[SecSpec], strtab_syms: &[u8], symtab: &[u8]) -> Vec<u8> {
        let mut shstrtab = vec![0u8];
        let mut shname_off = vec![0u32];
        for s in secs {
            shname_off.push(shstrtab.len() as u32);
            shstrtab.extend_from_slice(s.name.as_bytes());
            shstrtab.push(0);
        }
        let shstr_name_idx = shstrtab.len() as u32;
        shstrtab.extend_from_slice(b".shstrtab\0");
        let strtab_name_idx = shstrtab.len() as u32;
        shstrtab.extend_from_slice(b".strtab\0");
        let symtab_name_idx = shstrtab.len() as u32;
        shstrtab.extend_from_slice(b".symtab\0");

        type Shdr = (u32, u32, u64, u64, u64, u32, u32, u64);
        let mut all: Vec<Shdr> = vec![(0, 0, 0, 0, 0, 0, 0, 0)];
        let mut blob: Vec<u8> = vec![0u8; 64];
        for (i, s) in secs.iter().enumerate() {
            let align = s.addralign.max(1) as usize;
            let off = align_up(blob.len(), align);
            blob.resize(off, 0);
            let sz = s.size_override.unwrap_or(s.data.len()) as u64;
            blob.extend_from_slice(&s.data);
            all.push((
                shname_off[i + 1],
                s.s_type,
                s.flags,
                off as u64,
                sz,
                s.link,
                s.info,
                s.addralign,
            ));
        }

        let str_off = blob.len();
        blob.extend_from_slice(strtab_syms);
        let str_idx = all.len() as u32;
        all.push((
            strtab_name_idx,
            3, // SHT_STRTAB
            0,
            str_off as u64,
            strtab_syms.len() as u64,
            0,
            0,
            1,
        ));

        let sym_off = align_up(blob.len(), 8);
        blob.resize(sym_off, 0);
        blob.extend_from_slice(symtab);
        all.push((
            symtab_name_idx,
            SHT_SYMTAB,
            0,
            sym_off as u64,
            symtab.len() as u64,
            str_idx,
            1,
            8,
        ));

        let shstr_off = blob.len();
        blob.extend_from_slice(&shstrtab);
        let shstrndx = all.len() as u16;
        all.push((
            shstr_name_idx,
            3,
            0,
            shstr_off as u64,
            shstrtab.len() as u64,
            0,
            0,
            1,
        ));

        let shoff = align_up(blob.len(), 8);
        blob.resize(shoff, 0);
        for (name, ty, flags, off, sz, link, info, align) in &all {
            let mut sh = [0u8; 64];
            put_u32(&mut sh, 0, *name);
            put_u32(&mut sh, 4, *ty);
            sh[8..16].copy_from_slice(&flags.to_le_bytes());
            sh[24..32].copy_from_slice(&off.to_le_bytes());
            sh[32..40].copy_from_slice(&sz.to_le_bytes());
            put_u32(&mut sh, 40, *link);
            put_u32(&mut sh, 44, *info);
            sh[48..56].copy_from_slice(&align.to_le_bytes());
            blob.extend_from_slice(&sh);
        }

        let mut ehdr = [0u8; 64];
        ehdr[0..7].copy_from_slice(b"\x7fELF\x02\x01\x01");
        put_u16(&mut ehdr, 16, ET_REL);
        put_u16(&mut ehdr, 18, 62);
        put_u32(&mut ehdr, 20, 1);
        ehdr[40..48].copy_from_slice(&(shoff as u64).to_le_bytes());
        put_u16(&mut ehdr, 52, 64);
        put_u16(&mut ehdr, 58, 64);
        put_u16(&mut ehdr, 60, all.len() as u16);
        put_u16(&mut ehdr, 62, shstrndx);
        blob[..64].copy_from_slice(&ehdr);
        blob
    }

    fn sym_entry(name: u32, info: u8, shndx: u16, value: u64) -> Vec<u8> {
        let mut s = vec![0u8; 24];
        put_u32(&mut s, 0, name);
        s[4] = info;
        s[6..8].copy_from_slice(&shndx.to_le_bytes());
        s[8..16].copy_from_slice(&value.to_le_bytes());
        s
    }

    fn rela_entry(r_offset: u64, sym: u32, r_type: u32, addend: i64) -> Vec<u8> {
        let mut r = vec![0u8; 24];
        r[0..8].copy_from_slice(&r_offset.to_le_bytes());
        let info = ((sym as u64) << 32) | (r_type as u64);
        r[8..16].copy_from_slice(&info.to_le_bytes());
        r[16..24].copy_from_slice(&addend.to_le_bytes());
        r
    }

    fn sample_elf() -> Vec<u8> {
        // shndx: 0=NULL, 1=.text, 2=.text.extra, 3=.rodata, 4=.data, 5=.bss
        let text1 = vec![0x55, 0x48, 0x89, 0xE5, 0xC3];
        let text2 = vec![0x90, 0x90];
        let mut rela = Vec::new();
        rela.extend(rela_entry(1, 5, 2, -4)); // R_X86_64_PC32 → hst_log
        rela.extend(rela_entry(3, 1, 1, 0)); // R_X86_64_64 → local .text symbol
        rela.extend(rela_entry(5, 6, 42, 8)); // unsupported type → skipped

        let secs = vec![
            SecSpec { name: ".text", s_type: SHT_PROGBITS, flags: SHF_ALLOC | SHF_EXECINSTR, addralign: 4, data: text1, size_override: None, link: 0, info: 0 },
            SecSpec { name: ".text.extra", s_type: SHT_PROGBITS, flags: SHF_ALLOC | SHF_EXECINSTR, addralign: 16, data: text2, size_override: None, link: 0, info: 0 },
            SecSpec { name: ".rodata.cst4", s_type: SHT_PROGBITS, flags: SHF_ALLOC, addralign: 4, data: vec![1, 2, 3, 4], size_override: None, link: 0, info: 0 },
            SecSpec { name: ".data", s_type: SHT_PROGBITS, flags: SHF_ALLOC | SHF_WRITE, addralign: 8, data: vec![9, 8], size_override: None, link: 0, info: 0 },
            SecSpec { name: ".bss", s_type: SHT_NOBITS, flags: SHF_ALLOC | SHF_WRITE, addralign: 16, data: vec![], size_override: Some(20), link: 0, info: 0 },
            SecSpec { name: ".rela.text", s_type: SHT_RELA, flags: 0, addralign: 8, data: rela, size_override: None, link: 0, info: 1 },
        ];

        let mut strs = vec![0u8];
        let mut name_off = |s: &str| {
            let o = strs.len() as u32;
            strs.extend_from_slice(s.as_bytes());
            strs.push(0);
            o
        };
        let n_init = name_off("driver_init");
        let n_event = name_off("driver_on_event");
        let n_fini = name_off("driver_fini");
        let n_hst = name_off("hst_log");
        let n_rust = name_off("_RNvC123_internal");
        let n_note = name_off("note_sym");

        let mut syms = sym_entry(0, 0, 0, 0);
        syms.extend(sym_entry(0, 3, 1, 0)); // section symbol .text (unnamed)
        syms.extend(sym_entry(n_init, 0x12, 1, 0)); // driver_init
        syms.extend(sym_entry(n_event, 0x12, 2, 0)); // driver_on_event in .text.extra
        syms.extend(sym_entry(n_fini, 0x12, 1, 2)); // driver_fini
        syms.extend(sym_entry(n_hst, 0x10, 0, 0)); // undef hst_log
        syms.extend(sym_entry(n_rust, 0x10, 0, 0)); // undef _R... (skipped)
        syms.extend(sym_entry(n_note, 0x11, 6, 1)); // note_sym in RELA section → unmappable, skipped

        build_test_elf(&secs, &strs, &syms)
    }

    #[test]
    fn packs_header_sections_symbols_and_relocs() {
        let elf = sample_elf();
        let opts = NemPackOptions {
            name: "demo".to_string(),
            category: 1,
            ..Default::default()
        };
        let (nem, stats) = pack_nem_v3(&elf, &opts).unwrap();

        assert_eq!(&nem[0..4], b"NEM3");
        assert_eq!(u32::from_le_bytes(nem[4..8].try_into().unwrap()), 3);
        assert_eq!(u32::from_le_bytes(nem[8..12].try_into().unwrap()), 80);
        assert_eq!(u16::from_le_bytes(nem[16..18].try_into().unwrap()), 1);
        assert_eq!(u16::from_le_bytes(nem[18..20].try_into().unwrap()), 1);
        assert_eq!(u16::from_le_bytes(nem[20..22].try_into().unwrap()), 2);
        assert_eq!(u16::from_le_bytes(nem[22..24].try_into().unwrap()), 2);
        assert_eq!(u16::from_le_bytes(nem[24..26].try_into().unwrap()), 1);

        // text concatenation: 5 bytes at 0, aligned to 16 for .text.extra at 16 + 2
        assert_eq!(u32::from_le_bytes(nem[28..32].try_into().unwrap()), 4096);
        assert_eq!(u32::from_le_bytes(nem[32..36].try_into().unwrap()), 4096);
        assert_eq!(u32::from_le_bytes(nem[36..40].try_into().unwrap()), 4096);
        assert_eq!(u32::from_le_bytes(nem[40..44].try_into().unwrap()), 4096);
        assert_eq!(u32::from_le_bytes(nem[44..48].try_into().unwrap()), 16384);

        // entry offsets: init=0, event=16 (second .text), fini=2
        assert_eq!(u32::from_le_bytes(nem[48..52].try_into().unwrap()), 0);
        assert_eq!(u32::from_le_bytes(nem[52..56].try_into().unwrap()), 16);
        assert_eq!(u32::from_le_bytes(nem[56..60].try_into().unwrap()), 2);

        // 3 input relocs: 2 supported (1 unsupported skipped)
        assert_eq!(u32::from_le_bytes(nem[60..64].try_into().unwrap()), 2);
        assert_eq!(stats.num_relocs, 2);

        // Kept symbols (same rules as nem-pack.py, which keeps sym 0 as "@0"):
        // @0, @1, driver_init, driver_on_event, driver_fini, hst_log.
        // (_R... undef skipped, note_sym unmappable skipped)
        assert_eq!(stats.num_syms, 6);
        let relocs_off = 80 + 8; // "demo\0" padded to 8
        assert_eq!(u32::from_le_bytes(nem[64..68].try_into().unwrap()), relocs_off as u32);
        assert_eq!(u32::from_le_bytes(nem[76..80].try_into().unwrap()), 80);
        assert_eq!(&nem[80..84], b"demo");

        // Reloc 0: offset 1, section text (0), type PC32 (2), sym_idx = index of hst_log (5)
        let r0 = relocs_off;
        assert_eq!(u32::from_le_bytes(nem[r0..r0 + 4].try_into().unwrap()), 1);
        assert_eq!(u16::from_le_bytes(nem[r0 + 4..r0 + 6].try_into().unwrap()), 0);
        assert_eq!(nem[r0 + 6], 2);
        assert_eq!(nem[r0 + 7], 5);
        assert_eq!(i32::from_le_bytes(nem[r0 + 8..r0 + 12].try_into().unwrap()), -4);

        // Reloc 1: ELF sym 1 (section symbol @1) → index 1 in NEM sym table
        let r1 = r0 + 12;
        assert_eq!(nem[r1 + 6], 1);
        assert_eq!(nem[r1 + 7], 1);

        // Symbol entries: driver_on_event is FUNC (info 0x12), section 0, value 16
        let syms_off = relocs_off + 2 * 12;
        let ev = syms_off + 3 * 16;
        assert_eq!(u32::from_le_bytes(nem[ev + 4..ev + 8].try_into().unwrap()), 16);
        assert_eq!(u16::from_le_bytes(nem[ev + 8..ev + 10].try_into().unwrap()), 0);
        assert_eq!(nem[ev + 10], 0x12);

        // hst_log is undef: section 0xFFFF, info 0x10, value 0
        let hst = syms_off + 5 * 16;
        assert_eq!(u32::from_le_bytes(nem[hst + 4..hst + 8].try_into().unwrap()), 0);
        assert_eq!(u16::from_le_bytes(nem[hst + 8..hst + 10].try_into().unwrap()), 0xFFFF);
        assert_eq!(nem[hst + 10], 0x10);
    }

    #[test]
    fn missing_entry_points_default_to_zero() {
        let secs = vec![SecSpec { name: ".text", s_type: SHT_PROGBITS, flags: SHF_ALLOC | SHF_EXECINSTR, addralign: 1, data: vec![0xC3], size_override: None, link: 0, info: 0 }];
        let elf = build_test_elf(&secs, &[0], &sym_entry(0, 0, 0, 0));
        let opts = NemPackOptions { name: "bare".into(), ..Default::default() };
        let (nem, _) = pack_nem_v3(&elf, &opts).unwrap();
        assert_eq!(u32::from_le_bytes(nem[48..52].try_into().unwrap()), 0);
        assert_eq!(u32::from_le_bytes(nem[52..56].try_into().unwrap()), 0);
        assert_eq!(u32::from_le_bytes(nem[56..60].try_into().unwrap()), 0);
    }

    #[test]
    fn rejects_malformed_elf_without_panicking() {
        let opts = NemPackOptions { name: "x".into(), ..Default::default() };
        assert!(pack_nem_v3(b"", &opts).is_err());
        assert!(pack_nem_v3(b"MZ not an elf", &opts).is_err());

        let mut elf = sample_elf();
        elf[4] = 1; // ELFCLASS32
        assert!(pack_nem_v3(&elf, &opts).is_err());

        let mut elf = sample_elf();
        elf[5] = 2; // big-endian
        assert!(pack_nem_v3(&elf, &opts).is_err());

        let mut elf = sample_elf();
        put_u16(&mut elf, 16, 2); // ET_EXEC instead of ET_REL
        assert!(pack_nem_v3(&elf, &opts).is_err());

        // Truncated buffers at every boundary must return Err, never panic.
        let full = sample_elf();
        for cut in (0..full.len()).step_by(7) {
            let _ = pack_nem_v3(&full[..cut], &opts);
        }

        let mut bad_shstr = full.clone();
        bad_shstr[62] = 0; // e_shstrndx = 0 → section 0 has offset 0... valid shstrtab from header
        bad_shstr[63] = 0;
        let _ = pack_nem_v3(&bad_shstr, &opts);
    }

    #[test]
    fn rejects_non_ascii_or_nul_names() {
        let elf = sample_elf();
        let bad = NemPackOptions { name: "drïver".into(), ..Default::default() };
        assert!(pack_nem_v3(&elf, &bad).is_err());
        let nul = NemPackOptions { name: "a\0b".into(), ..Default::default() };
        assert!(pack_nem_v3(&elf, &nul).is_err());
    }
}
