use crate::config::Config;
use crate::discovery::Discovery;
use anyhow::{Context, Result};
use colored::*;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Instant;

const BLOCK_SIZE: usize = 4096;
const SECTOR_SIZE: usize = 512;
const DIRENTRY_SIZE: usize = 128;
const NAME_MAX: usize = 48;
const INLINE_MAX: usize = 16;
const SUPERBLOCK_MAGIC_NE2: u32 = 0x0032454E;
const MODE_DIR: u16 = 0x0040;
const MODE_FILE: u16 = 0x0080;
const PERM_R: u16 = 0x0001;
const PERM_W: u16 = 0x0002;
const PERM_X: u16 = 0x0004;

/// Regiones libres que caben en un nodo tipo 3 de 4 KB:
/// `(4096 - 8 header - 8 next_lba) / 12`.
const REGIONS_PER_NODE: usize = 340;

/// One NE2 free-list region: `(start_lba, length_in_sectors)`.
type FreeRegion = (u64, u32);

/// The plan produced by [`plan_freelist`]: `(node_lbas, adjusted_regions)`.
type FreelistPlan = (Vec<u64>, Vec<FreeRegion>);

/// Plan the free-list node chain.
///
/// The first node is placed at `first_lba`. If the region list needs more than
/// one node, the extra nodes are reserved from the front of the first free
/// region (which is shrunk accordingly). Returns `(node_lbas, adjusted_regions)`.
fn plan_freelist(
    mut free_regions: Vec<FreeRegion>,
    first_lba: u64,
) -> Result<FreelistPlan> {
    if free_regions.is_empty() {
        return Ok((Vec::new(), free_regions));
    }
    let num_nodes = free_regions.len().div_ceil(REGIONS_PER_NODE);
    let mut node_lbas = vec![first_lba];
    let extra = num_nodes - 1;
    if extra > 0 {
        let (start, len) = free_regions[0];
        if (len as usize) < extra {
            anyhow::bail!(
                "not enough contiguous free space to store {} free-list chain nodes",
                num_nodes
            );
        }
        for i in 0..extra {
            node_lbas.push(start + i as u64);
        }
        if len as usize == extra {
            free_regions.remove(0);
        } else {
            free_regions[0] = (start + extra as u64, len - extra as u32);
        }
    }
    Ok((node_lbas, free_regions))
}

fn crc32(data: &[u8]) -> u32 {
    let mut crc = 0xFFFFFFFFu32;
    for &b in data {
        crc ^= b as u32;
        for _ in 0..8 {
            if crc & 1 != 0 {
                crc = (crc >> 1) ^ 0xEDB88320;
            } else {
                crc >>= 1;
            }
        }
    }
    crc ^ 0xFFFFFFFF
}

fn default_perms(name: &str) -> u16 {
    let u = name.to_uppercase();
    if u.ends_with(".NXE") || u.ends_with(".COM") || u.ends_with(".EXE") { return PERM_R | PERM_X; }
    if u.ends_with(".NEM") { return PERM_R; }
    if u.ends_with(".NXL") { return PERM_R | PERM_X; }
    if u.ends_with(".BAT") || u.ends_with(".CMD") { return PERM_R | PERM_X; }
    if u.ends_with(".SYS") { return PERM_R; }
    if u.ends_with(".CFG") || u.ends_with(".INI") { return PERM_R | PERM_W; }
    if u.ends_with(".TXT") || u.ends_with(".MD") || u.ends_with(".LOG") { return PERM_R | PERM_W; }
    PERM_R | PERM_W
}

fn make_direntry(
    name: &str,
    mode: u16,
    size: u64,
    extent_lba: u64,
    extent_count: u32,
    inline_data: &[u8],
    checksum: u32,
) -> Result<Vec<u8>> {
    // `DirEntryV2` stores the name inline in a fixed 128-byte record and the
    // B-tree key is the full name. Truncating here produced entries whose key
    // and stored name disagreed (NeoDOS #759), so reject the build instead.
    if name.len() > NAME_MAX {
        anyhow::bail!(
            "NE2 entry name is {} bytes, maximum is {} (names are never truncated): {:?}",
            name.len(),
            NAME_MAX,
            name
        );
    }
    let mut buf = vec![0u8; DIRENTRY_SIZE];
    let nl = name.len();
    buf[0] = nl as u8;
    buf[1..=nl].copy_from_slice(&name.as_bytes()[..nl]);
    let off_inline = 1 + NAME_MAX;
    let il = inline_data.len().min(INLINE_MAX);
    buf[off_inline..off_inline + il].copy_from_slice(&inline_data[..il]);
    let mut off = off_inline + INLINE_MAX;
    put_u16_le(&mut buf, off, mode); off += 2;
    put_u64_le(&mut buf, off, size); off += 8;
    put_u64_le(&mut buf, off, 0); off += 8;
    put_u64_le(&mut buf, off, 0); off += 8;
    put_u32_le(&mut buf, off, checksum); off += 4;
    put_u32_le(&mut buf, off, il as u32); off += 4;
    put_u64_le(&mut buf, off, extent_lba); off += 8;
    put_u32_le(&mut buf, off, extent_count);
    Ok(buf)
}

/// Serialize a NE2 directory leaf.
///
/// Layout: `[u16 type=1][u16 count][u32 crc][ (u16 key_len)(key)(u16 val_len)(value) ... ]`
/// Payload available for entries is `BLOCK_SIZE - LEAF_HEADER`.
///
/// Fail-fast invariant: the declared `count` must always equal the number of
/// entries actually serialized.  If the caller passes more entries than fit in a
/// single leaf, this returns an error instead of writing a partial leaf (which
/// would corrupt directory lookups).  Multi-block directory leaves are
/// intentionally not implemented here — callers must rebalance directories.
fn make_btree_leaf(dirpath: &str, entries: &[(Vec<u8>, Vec<u8>)]) -> Result<Vec<u8>> {
    const LEAF_HEADER: usize = 8; // u16 type + u16 count + u32 crc
    let available = BLOCK_SIZE - LEAF_HEADER;
    let mut data = vec![0u8; BLOCK_SIZE];
    let mut off = LEAF_HEADER;
    let mut serialized = 0usize;
    let mut required = 0usize;
    let mut overflowed = false;
    for (key, value) in entries {
        let entry_size = 4 + key.len() + value.len();
        required += entry_size;
        // Once an entry no longer fits, stop serializing so the leaf remains a
        // sorted prefix; keep counting `required` for the diagnostic.
        if !overflowed && off + entry_size <= BLOCK_SIZE {
            put_u16_le(&mut data, off, key.len() as u16); off += 2;
            data[off..off + key.len()].copy_from_slice(key); off += key.len();
            put_u16_le(&mut data, off, value.len() as u16); off += 2;
            data[off..off + value.len()].copy_from_slice(value); off += value.len();
            serialized += 1;
        } else {
            overflowed = true;
        }
    }
    if overflowed || serialized != entries.len() {
        anyhow::bail!(
            "NE2 directory leaf overflow in '{}': {} entries requested, only {} fit \
             in a single {} byte leaf ({} bytes available for entries, {} bytes required). \
             Rebalance this directory (multi-block directory support is not implemented).",
            dirpath,
            entries.len(),
            serialized,
            BLOCK_SIZE,
            available,
            required
        );
    }
    put_u16_le(&mut data, 0, 1);
    put_u16_le(&mut data, 2, entries.len() as u16);
    let cksum = crc32(&data[8..]);
    put_u32_le(&mut data, 4, cksum);
    Ok(data)
}

/// Split directory entries into leaf-sized chunks (by serialized bytes).
fn leaf_chunks_of(entries: &[(Vec<u8>, Vec<u8>)]) -> Vec<Vec<usize>> {
    let mut chunks: Vec<Vec<usize>> = Vec::new();
    let mut cur: Vec<usize> = Vec::new();
    let mut used = 0usize;
    for (i, (k, v)) in entries.iter().enumerate() {
        let sz = 4 + k.len() + v.len();
        if !cur.is_empty() && used + sz > BLOCK_SIZE - 8 {
            chunks.push(core::mem::take(&mut cur));
            used = 0;
        }
        cur.push(i);
        used += sz;
    }
    if !cur.is_empty() { chunks.push(cur); }
    if chunks.is_empty() { chunks.push(Vec::new()); }
    chunks
}

/// Serialize a directory B-tree: leaves first, then (if more than one leaf) a
/// single internal node pointing at them. `lbas` holds one LBA per node, leaves
/// first; the internal node (last) references the leaves' LBAs.
fn build_dir_nodes(entries: &[(Vec<u8>, Vec<u8>)], lbas: &[u64]) -> Result<Vec<Vec<u8>>> {
    let chunks = leaf_chunks_of(entries);
    let mut out: Vec<Vec<u8>> = Vec::with_capacity(lbas.len());
    for (ci, idxs) in chunks.iter().enumerate() {
        let chunk: Vec<(Vec<u8>, Vec<u8>)> = idxs.iter().map(|&i| entries[i].clone()).collect();
        out.push(make_btree_leaf("<dir>", &chunk)?);
        let _ = ci;
    }
    if chunks.len() > 1 {
        let mut node = vec![0u8; BLOCK_SIZE];
        put_u16_le(&mut node, 0, 0); // node_type = internal
        put_u16_le(&mut node, 2, chunks.len() as u16);
        let mut off = 8usize;
        for (ci, idxs) in chunks.iter().enumerate() {
            let key: &[u8] = if ci == 0 { &[] } else { entries[idxs[0]].0.as_slice() };
            put_u16_le(&mut node, off, key.len() as u16); off += 2;
            node[off..off + key.len()].copy_from_slice(key); off += key.len();
            put_u16_le(&mut node, off, 8); off += 2;
            put_u64_le(&mut node, off, lbas[ci]); off += 8;
        }
        let cksum = crc32(&node[8..]);
        put_u32_le(&mut node, 4, cksum);
        out.push(node);
    }
    Ok(out)
}

/// Flush a bucket of locale NLTs into `/System/Locale/<dir>/`.
fn push_locale_bucket(
    files: &mut Vec<FileEntry>,
    loc_dirs: &[String],
    idx: usize,
    bucket: &mut Vec<(String, Vec<u8>)>,
) {
    let dir = &loc_dirs[idx];
    for (fname, content) in bucket.drain(..) {
        files.push(FileEntry {
            name: format!("/NeoDOS/System/Globalization/{}/{}", dir, fname),
            content,
            mode: MODE_FILE | PERM_R,
            is_dir: false,
        });
    }
}

fn put_u16_le(buf: &mut [u8], off: usize, val: u16) {
    buf[off] = (val & 0xFF) as u8;
    buf[off + 1] = ((val >> 8) & 0xFF) as u8;
}

fn put_u32_le(buf: &mut [u8], off: usize, val: u32) {
    buf[off] = (val & 0xFF) as u8;
    buf[off + 1] = ((val >> 8) & 0xFF) as u8;
    buf[off + 2] = ((val >> 16) & 0xFF) as u8;
    buf[off + 3] = ((val >> 24) & 0xFF) as u8;
}

fn put_u64_le(buf: &mut [u8], off: usize, val: u64) {
    put_u32_le(buf, off, (val & 0xFFFFFFFF) as u32);
    put_u32_le(buf, off + 4, ((val >> 32) & 0xFFFFFFFF) as u32);
}

fn read_u64_le(buf: &[u8], off: usize) -> u64 {
    let lo = u64::from(buf[off]) | (u64::from(buf[off + 1]) << 8) | (u64::from(buf[off + 2]) << 16) | (u64::from(buf[off + 3]) << 24);
    let hi = u64::from(buf[off + 4]) | (u64::from(buf[off + 5]) << 8) | (u64::from(buf[off + 6]) << 16) | (u64::from(buf[off + 7]) << 24);
    lo | (hi << 32)
}

struct FileEntry {
    name: String,
    content: Vec<u8>,
    mode: u16,
    is_dir: bool,
}

pub fn build_ne2_image(cfg: &Config, disc: &Discovery, output: &Path, label: &str, blocks: u64, build_drivers: bool) -> Result<()> {
    let start = Instant::now();
    println!("{} Building NE2 filesystem image...", "[*]".bold().cyan());
    // #21: never package stale NEM drivers. If drivers were not built in this
    // process, build them now so collect_files() uses the fresh
    // /tmp/nem_drivers_<pid> output instead of the gitignored data/nem_bin/**
    // fallback (NeoDOS #491).
    if build_drivers {
        if let Err(err) = crate::build::ensure_nem_drivers(disc) {
            eprintln!(
                "{} Could not build NEM drivers: {:#}. Falling back to any existing \
                 data/nem_bin output, which may be stale.",
                "[!]".bold().yellow(),
                err
            );
        }
    }
    let files = collect_files(cfg, disc)?;

    // Guard against silently packaging a driverless image: Boot-critical
    // driver tests (e.g. ob_set_datetime_rtc_write_acks) fail when no NEM
    // driver is present, which is confusing if the image looked "successful".
    let nem_count = files
        .iter()
        .filter(|f| f.name.starts_with("/NeoDOS/System/drivers/") && f.name.ends_with(".nem"))
        .count();
    if nem_count == 0 {
        eprintln!(
            "{} WARNING: packaging an image with 0 NEM drivers. No *.nem was found under \
             data/nem_bin or the build output. Boot-time driver tests will fail; use a full \
             'neodev build --image' (without --quick/--no-build).",
            "[!]".bold().yellow()
        );
    }

    let root_marker = "/";
    let mut dir_tree: HashMap<String, Vec<FileEntry>> = HashMap::new();
    dir_tree.insert(root_marker.to_string(), vec![]);
    for entry in &files {
        let path = entry.name.trim_start_matches('/');
        let parts: Vec<&str> = path.split('/').collect();
        let filename = parts.last().unwrap_or(&"");
        let parent = if parts.len() > 1 { format!("/{}", parts[..parts.len() - 1].join("/")) } else { root_marker.to_string() };
        dir_tree.entry(parent.clone()).or_default().push(FileEntry { name: filename.to_string(), content: entry.content.clone(), mode: entry.mode, is_dir: false });
        for i in 1..parts.len() {
            let dir_path = format!("/{}", parts[..i].join("/"));
            let dir_parent = if i > 1 { format!("/{}", parts[..i - 1].join("/")) } else { root_marker.to_string() };
            let dir_name = parts[i - 1].to_string();
            let already = dir_tree.get(&dir_parent).is_some_and(|entries| entries.iter().any(|e| e.name == dir_name && e.is_dir));
            if !already {
                dir_tree.entry(dir_parent).or_default().push(FileEntry { name: dir_name, content: vec![], mode: MODE_DIR | PERM_R | PERM_W | PERM_X | 0x0010, is_dir: true });
            }
            dir_tree.entry(dir_path).or_default();
        }
    }

    let mut dir_paths: Vec<&String> = dir_tree.keys().collect();
    // Deterministic layout: depth first, then path. A HashMap iteration order
    // made the LBA assignment change on every build, which exposed
    // layout-dependent FS/runtime corruption and made failures unreproducible.
    dir_paths.sort_by(|a, b| {
        a.matches('/')
            .count()
            .cmp(&b.matches('/').count())
            .then_with(|| a.as_str().cmp(b.as_str()))
    });

    // ── Directory layout (multi-leaf, NeoDOS #396) ─────────────────
    // Each directory is a B-tree: one or more leaf nodes (type 1) plus, if the
    // entries do not fit in a single leaf, one internal node (type 0) pointing
    // at the leaves. Directory nodes start at block 2 (0/1 reserved).
    type DirEntries = Vec<(Vec<u8>, Vec<u8>)>; // (name, 128-byte direntry)
    let mut dir_entries: HashMap<String, DirEntries> = HashMap::new();
    for dirpath in dir_paths.iter() {
        let mut node_entries: DirEntries = vec![];
        if let Some(entries) = dir_tree.get(*dirpath) {
            for entry in entries {
                let checksum = crc32(&entry.content);
                let value = if entry.is_dir || entry.content.len() > INLINE_MAX {
                    // extent_lba/count se rellenan más tarde (raíz de subdir /
                    // extent de datos).
                    make_direntry(&entry.name, entry.mode, entry.content.len() as u64, 0, 0, &[], checksum)
                } else {
                    make_direntry(&entry.name, entry.mode, entry.content.len() as u64, 0, 0, &entry.content, checksum)
                }
                .with_context(|| format!("NE2 directory '{}'", dirpath))?;
                node_entries.push((entry.name.as_bytes().to_vec(), value));
            }
        }
        node_entries.sort_by(|a, b| a.0.cmp(&b.0));
        dir_entries.insert((*dirpath).clone(), node_entries);
    }

    // Asignar LBAs consecutivas a todos los nodos de cada directorio (hojas y,
    // si hace falta, un nodo interno). La raíz es el interno o la única hoja.
    let mut next_lba: u64 = 2;
    let mut dir_lbas: HashMap<String, (Vec<u64>, usize)> = HashMap::new();
    for dirpath in dir_paths.iter() {
        let chunks = leaf_chunks_of(dir_entries.get(*dirpath).unwrap());
        let num_leaves = chunks.len();
        let has_internal = num_leaves > 1;
        if has_internal && num_leaves > 60 {
            anyhow::bail!(
                "NE2 directory '{}' needs {} leaves; multi-level internal nodes are not implemented",
                dirpath, num_leaves
            );
        }
        let num_nodes = num_leaves + if has_internal { 1 } else { 0 };
        let lbas: Vec<u64> = (0..num_nodes as u64).map(|i| next_lba + i).collect();
        let root_idx = if has_internal { num_leaves } else { 0 };
        dir_lbas.insert((*dirpath).clone(), (lbas, root_idx));
        next_lba += num_nodes as u64;
    }
    let dir_lba_map: HashMap<String, u64> = dir_lbas
        .iter()
        .map(|(k, (lbas, ri))| (k.clone(), lbas[*ri]))
        .collect();

    // Rellenar la raíz de cada subdirectorio en su DirEntry (offset 99).
    for dirpath in dir_paths.iter() {
        let subdirs: Vec<String> = dir_tree
            .get(*dirpath)
            .map(|es| es.iter().filter(|e| e.is_dir).map(|e| {
                if *dirpath == root_marker { format!("/{}", e.name) }
                else { format!("/{}/{}", dirpath.trim_start_matches('/'), e.name) }
            }).collect())
            .unwrap_or_default();
        if let Some(entries) = dir_entries.get_mut(*dirpath) {
            for sub in &subdirs {
                let name = sub.rsplit('/').next().unwrap_or("").as_bytes();
                let lba = dir_lba_map.get(sub).copied().unwrap_or(0);
                // Block 1 is the free-list node in builder images and blocks
                // 0/1 are reserved. An empty directory must use 0, never a
                // reserved LBA (deep fsck rejects <2).
                let lba = if lba < 2 { 0 } else { lba };
                if let Some((_, v)) = entries.iter_mut().find(|(k, _)| k.as_slice() == name) {
                    put_u64_le(v, 99, lba);
                }
            }
        }
    }

    // Asignar extents de datos (después de todos los nodos de directorio) y
    // rellenarlos en las entradas.
    for dirpath in dir_paths.iter() {
        let mut files: Vec<(String, usize)> = dir_tree
            .get(*dirpath)
            .map(|es| es.iter().filter(|e| !e.is_dir && e.content.len() > INLINE_MAX)
                .map(|e| (e.name.clone(), e.content.len())).collect())
            .unwrap_or_default();
        // Stable extent order within a directory (independent of collect_files).
        files.sort_by(|a, b| a.0.cmp(&b.0));
        for (fname, len) in files {
            let block_count = len.div_ceil(BLOCK_SIZE);
            let extent_lba = next_lba;
            next_lba += block_count as u64;
            if let Some(entries) = dir_entries.get_mut(*dirpath) {
                if let Some((_, v)) = entries.iter_mut().find(|(k, _)| k.as_slice() == fname.as_bytes()) {
                    put_u64_le(v, 99, extent_lba);
                    put_u32_le(v, 107, block_count as u32);
                }
            }
        }
    }

    let total_blocks = next_lba.max(blocks);
    let image_size = (total_blocks as usize) * BLOCK_SIZE;
    let mut image = vec![0u8; image_size];

    let root_lba = dir_lba_map.get(root_marker).copied().unwrap_or(1);

    // NE2 v2 free list (NeoDOS #15): type-3 node(s) holding the free regions.
    // The first node lives at block 1 (unused by the directory/data allocator,
    // which starts at block 2); if the region list does not fit in one node,
    // the extra chain nodes are reserved from the front of the free space.
    let free_regions: Vec<(u64, u32)> = if next_lba < total_blocks {
        vec![(next_lba, (total_blocks - next_lba) as u32)]
    } else {
        Vec::new()
    };
    let (node_lbas, free_regions) = plan_freelist(free_regions, 1)?;
    let freelist_lba: u64 = node_lbas.first().copied().unwrap_or(0);
    for (idx, &lba) in node_lbas.iter().enumerate() {
        let start = (idx * REGIONS_PER_NODE).min(free_regions.len());
        let end = (start + REGIONS_PER_NODE).min(free_regions.len());
        let chunk = &free_regions[start..end];
        let mut node = vec![0u8; BLOCK_SIZE];
        put_u16_le(&mut node, 0, 3); // node_type = freelist
        put_u16_le(&mut node, 2, chunk.len() as u16);
        let mut off = 8usize;
        for (rs, rl) in chunk {
            put_u64_le(&mut node, off, *rs); off += 8;
            put_u32_le(&mut node, off, *rl); off += 4;
        }
        let next = node_lbas.get(idx + 1).copied().unwrap_or(0);
        put_u64_le(&mut node, off, next); // next_lba (0 = end of chain)
        let cksum = crc32(&node[8..]);
        put_u32_le(&mut node, 4, cksum);
        let block_off = (lba as usize) * BLOCK_SIZE;
        image[block_off..block_off + BLOCK_SIZE].copy_from_slice(&node);
    }

    let label_bytes = label.as_bytes();
    let extra_nodes = node_lbas.len().saturating_sub(1) as u64;
    let num_free: u64 = free_regions.iter().map(|(_, l)| *l as u64).sum();
    let mut sb = vec![0u8; SECTOR_SIZE];
    put_u32_le(&mut sb, 0, SUPERBLOCK_MAGIC_NE2);
    put_u32_le(&mut sb, 4, 2);
    put_u64_le(&mut sb, 8, root_lba);
    put_u64_le(&mut sb, 16, 1);
    put_u64_le(&mut sb, 24, 0);
    put_u64_le(&mut sb, 32, total_blocks);
    put_u64_le(&mut sb, 40, next_lba + extra_nodes);
    put_u64_le(&mut sb, 48, num_free);
    sb[56] = label_bytes.len().min(32) as u8;
    let lbl_len = label_bytes.len().min(32);
    sb[57..57 + lbl_len].copy_from_slice(&label_bytes[..lbl_len]);
    put_u64_le(&mut sb, 93, freelist_lba);
    put_u64_le(&mut sb, 101, 0); // snapshot_table_lba
    // CRC32 over the whole 512-byte superblock with the checksum field
    // (offset 109) zeroed. Must match the kernel's `superblock_crc`.
    let cksum = crc32(&sb[..SECTOR_SIZE]);
    put_u32_le(&mut sb, 109, cksum);
    image[..SECTOR_SIZE].copy_from_slice(&sb);

    // Escribir los nodos B-tree de cada directorio (hojas + interno).
    for dirpath in dir_paths.iter() {
        let entries = dir_entries.get(*dirpath).unwrap();
        let (lbas, _) = dir_lbas.get(*dirpath).unwrap();
        let nodes = build_dir_nodes(entries, lbas)?;
        for (ni, data) in nodes.iter().enumerate() {
            let off = (lbas[ni] as usize) * BLOCK_SIZE;
            if off + BLOCK_SIZE <= image.len() { image[off..off + BLOCK_SIZE].copy_from_slice(data); }
        }
    }

    // Escribir los bloques de datos de los ficheros.
    for (dirpath, entries) in &dir_tree {
        for entry in entries {
            if entry.is_dir || entry.content.len() <= INLINE_MAX { continue; }
            if let Some(des) = dir_entries.get(dirpath) {
                if let Some((_, v)) = des.iter().find(|(k, _)| k.as_slice() == entry.name.as_bytes()) {
                    let extent_lba = read_u64_le(v, 99);
                    let block_count = entry.content.len().div_ceil(BLOCK_SIZE);
                    let block_start = (extent_lba as usize) * BLOCK_SIZE;
                    for i in 0..block_count {
                        let chunk_start = i * BLOCK_SIZE;
                        let chunk_end = (chunk_start + BLOCK_SIZE).min(entry.content.len());
                        let data = &entry.content[chunk_start..chunk_end];
                        let dest = block_start + i * BLOCK_SIZE;
                        if dest + data.len() <= image.len() { image[dest..dest + data.len()].copy_from_slice(data); }
                    }
                }
            }
        }
    }

    std::fs::write(output, &image).context("Failed to write NE2 image")?;
    let actual = std::fs::metadata(output)?.len();
    let total_entries: usize = dir_entries.values().map(|v| v.len()).sum();
    println!("{} NE2 image: {} ({} blocks, {} entries)", "[✓]".bold().green(), output.display(), total_blocks, total_entries);
    println!("  Size: {} ({:.1} MB)", fmt_size(actual), actual as f64 / 1_048_576.0);
    println!("  Duration: {:.1}s", start.elapsed().as_secs_f64());
    Ok(())
}

/// Decode standard base64 (padding optional). Used to turn the host's PEM CA
/// bundle into DER; no external dependency is pulled in for it.
fn base64_decode(input: &[u8]) -> Vec<u8> {
    fn value(c: u8) -> Option<u8> {
        match c {
            b'A'..=b'Z' => Some(c - b'A'),
            b'a'..=b'z' => Some(c - b'a' + 26),
            b'0'..=b'9' => Some(c - b'0' + 52),
            b'+' => Some(62),
            b'/' => Some(63),
            _ => None,
        }
    }
    let mut out = Vec::with_capacity(input.len() / 4 * 3);
    let mut acc: u32 = 0;
    let mut bits = 0u32;
    for &c in input {
        if c == b'=' {
            break;
        }
        let Some(v) = value(c) else { continue };
        acc = (acc << 6) | v as u32;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
        }
    }
    out
}

/// Build the on-disk trust bundle: every `CERTIFICATE` block of the host PEM
/// store, base64-decoded and concatenated as DER.
///
/// `NEODOS_TRUST_BUNDLE` overrides the source path (CI, tests, a pinned store).
/// With no source the bundle is omitted and HTTPS fails closed.
fn trust_bundle_der() -> Option<Vec<u8>> {
    let path = std::env::var("NEODOS_TRUST_BUNDLE").unwrap_or_else(|_| {
        "/etc/pki/ca-trust/extracted/pem/tls-ca-bundle.pem".to_string()
    });
    let pem = std::fs::read(&path).ok()?;
    let mut der = Vec::new();
    let mut rest: &[u8] = &pem;
    const BEGIN: &[u8] = b"-----BEGIN CERTIFICATE-----";
    const END: &[u8] = b"-----END CERTIFICATE-----";
    while let Some(start) = find_bytes(rest, BEGIN) {
        let after = &rest[start + BEGIN.len()..];
        let Some(end) = find_bytes(after, END) else { break };
        der.extend_from_slice(&base64_decode(&after[..end]));
        rest = &after[end + END.len()..];
    }
    if der.is_empty() {
        return None;
    }
    // Versioned bundle: magic | version u16 | reserved u16 | built u32 | count u32.
    // `SOURCE_DATE_EPOCH` keeps the image reproducible.
    let built: u32 = std::env::var("SOURCE_DATE_EPOCH")
        .ok()
        .and_then(|v| v.parse::<u32>().ok())
        .unwrap_or_else(|| {
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs() as u32)
                .unwrap_or(0)
        });
    let count = (0..)
        .map(|i| {
            // Count the DER structures we just concatenated.
            let _ = i;
        });
    let _ = count;
    let cert_count = count_certificates(&der);
    let mut out = Vec::with_capacity(16 + der.len());
    out.extend_from_slice(b"NDTB");
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&built.to_le_bytes());
    out.extend_from_slice(&(cert_count as u32).to_le_bytes());
    out.extend_from_slice(&der);
    Some(out)
}

/// Number of DER SEQUENCEs in a concatenated certificate payload.
fn count_certificates(der: &[u8]) -> usize {
    let mut count = 0;
    let mut pos = 0usize;
    while pos + 2 <= der.len() {
        if der[pos] != 0x30 {
            break;
        }
        let first = der[pos + 1] as usize;
        let (len, hdr) = if first & 0x80 == 0 {
            (first, 2usize)
        } else {
            let n = first & 0x7f;
            if n == 0 || n > 4 || pos + 2 + n > der.len() {
                break;
            }
            let mut v = 0usize;
            for i in 0..n {
                v = (v << 8) | der[pos + 2 + i] as usize;
            }
            (v, 2 + n)
        };
        let end = pos + hdr + len;
        if end > der.len() {
            break;
        }
        count += 1;
        pos = end;
    }
    count
}

fn find_bytes(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

/// Recursively collect `packages/tzdata/Zoneinfo` files as `/`-separated relative paths.
fn collect_zone_files(root: &Path, dir: &Path, out: &mut Vec<(String, Vec<u8>)>) -> Result<()> {
    let mut entries: Vec<_> = std::fs::read_dir(dir)?.filter_map(|e| e.ok()).collect();
    entries.sort_by_key(|e| e.file_name());
    for entry in entries {
        let path = entry.path();
        if path.is_dir() {
            collect_zone_files(root, &path, out)?;
        } else if path.is_file() {
            let rel = path
                .strip_prefix(root)
                .with_context(|| format!("zoneinfo path {}", path.display()))?
                .to_string_lossy()
                .replace('\\', "/");
            let content = std::fs::read(&path)?;
            out.push((rel, content));
        }
    }
    Ok(())
}

fn collect_files(cfg: &Config, disc: &Discovery) -> Result<Vec<FileEntry>> {
    let mut files: Vec<FileEntry> = vec![];
    let root = &cfg.neodos_root;

    files.push(FileEntry { name: "/README.TXT".into(), content: b"Welcome to NeoDOS v2!\r\n".to_vec(), mode: MODE_FILE | PERM_R | PERM_W, is_dir: false });
    files.push(FileEntry { name: "/Temp/.empty".into(), content: vec![], mode: MODE_FILE | PERM_R | PERM_W, is_dir: false });
    // #398: top-level directories of the target layout. `\Users` is populated
    // at boot by the profile service; the rest are placeholders for installers.
    for dir in &["/Program Files", "/ProgramData", "/Users"] {
        files.push(FileEntry { name: (*dir).into(), content: vec![], mode: MODE_DIR | PERM_R | PERM_W, is_dir: true });
    }

    // Host-provided shell script for the new-disk write test. Keeping the
    // commands in the host test script (not in the guest binary) lets the test
    // change without rebuilding the kernel/neodisk.
    let shelltest = root.join("data").join("SHELLTEST.CMD");
    if shelltest.exists() {
        files.push(FileEntry {
            name: "/SHELLTEST.CMD".into(),
            content: std::fs::read(&shelltest)?,
            mode: MODE_FILE | PERM_R | PERM_W,
            is_dir: false,
        });
    }

    let hiv_path = root.join("data").join("system.hiv");
    if hiv_path.exists() {
        let content = std::fs::read(&hiv_path)?;
        files.push(FileEntry { name: "/NeoDOS/System/config/SYSTEM.hiv".into(), content, mode: MODE_FILE | PERM_R, is_dir: false });
    }
    let software_path = root.join("data").join("software.hiv");
    if software_path.exists() {
        let content = std::fs::read(&software_path)?;
        files.push(FileEntry { name: "/NeoDOS/System/config/SOFTWARE.hiv".into(), content, mode: MODE_FILE | PERM_R, is_dir: false });
    }
    let user_path = root.join("data").join("user.hiv");
    if user_path.exists() {
        let content = std::fs::read(&user_path)?;
        files.push(FileEntry { name: "/NeoDOS/System/config/USER.hiv".into(), content, mode: MODE_FILE | PERM_R, is_dir: false });
    }

    // A single NE2 directory leaf holds ~28 entries (4096 B block, 8 B header,
    // then 4 + len(name) + 128 B per entry).  Keep each group under that
    // capacity: `build_ne2_image` fails fast on a leaf overflow instead of
    // silently truncating entries.
    let programs_nxe = &[
        "neoshell", "neoinit", "cmdtest", "cd", "corehelp",
        "datetime", "neomem", "echo", "label",
        "coretype", "corecls", "corecopy", "coredel",
        "coreren", "coremd", "corerd", "drives", "ps", "coredir",
        "poweroff", "colors", "neokey",
        "nxres", "nxlocale", "nxverify", "neoget", "ping", "hostname", "neologon",
        "who", "logoff", "neodisk",
    ];
    let tools_nxe = &[
        "kill", "pri", "fsck", "ndreg", "loadnem", "progress",
        "neotop", "dhcpd", "netcfg", "netapplier", "netd", "ipconfig", "cpuinfo", "neolocale", "neocfg", "dhcptest",
        "nslookup", "ntpd", "snapshot", "tcptest", "netsrv", "netcli", "neocurl", "httptest", "uptime", "keyread",
        // Moved out of /Programs to keep its single leaf within capacity.
        // The shell PATH includes System/Tools, so they stay discoverable.
        "reboot", "shtest", "stresscmd", "tree", "ver", "vol", "certctl", "powercfg",
        "net",
    ];

    // Image layout: the project config owns the `/NeoDOS/System` list and
    // every other discovered binary goes to `/NeoDOS/System/Tools`. When the
    // project does not configure it, keep the historical lists so older
    // checkouts keep booting.
    let (system_bins, tools_bins): (Vec<String>, Vec<String>) = if cfg.system_bins.is_empty() {
        (
            programs_nxe.iter().map(|s| s.to_string()).collect(),
            tools_nxe.iter().map(|s| s.to_string()).collect(),
        )
    } else {
        let mut tools: Vec<String> = Vec::new();
        for project in &disc.user_bins {
            if !cfg.system_bins.iter().any(|n| n == &project.name)
                && root.join("userbin").join(format!("{}.nxe", project.name)).exists()
            {
                tools.push(project.name.clone());
            }
        }
        (cfg.system_bins.clone(), tools)
    };
    for name in system_bins.iter().chain(tools_bins.iter()) {
        // #398: system binaries live under `\NeoDOS\System`. A NE2 directory
        // leaf holds ~28 entries and multi-block directories are not
        // implemented, so the extra tools keep a subdirectory instead of
        // overflowing the core leaf.
        let subdir = if system_bins.contains(name) { "NeoDOS/System" } else { "NeoDOS/System/Tools" };
        let p = root.join("userbin").join(format!("{}.nxe", name));
        if p.exists() {
            let content = std::fs::read(&p)?;
            files.push(FileEntry { name: format!("/{}/{}.nxe", subdir, name), content, mode: MODE_FILE | default_perms(&format!("{}.NXE", name)), is_dir: false });
        }
        // App resources packaged next to the binary (`resources/**`), used
        // when running unpackaged from the image.
        if let Some(project) = disc.user_bins.iter().find(|proj| &proj.name == name) {
            let rdir = project.path.join("resources");
            if rdir.is_dir() {
                let mut rels: Vec<(String, Vec<u8>)> = Vec::new();
                fn walk(rdir: &Path, cur: &Path, out: &mut Vec<(String, Vec<u8>)>) -> Result<()> {
                    let mut entries: Vec<_> = std::fs::read_dir(cur)?.filter_map(|e| e.ok()).collect();
                    entries.sort_by_key(|e| e.file_name());
                    for e in entries {
                        let path = e.path();
                        if path.is_dir() {
                            walk(rdir, &path, out)?;
                        } else if path.is_file() {
                            let rel = path.strip_prefix(rdir)?.to_string_lossy().replace('\\', "/");
                            out.push((rel, std::fs::read(&path)?));
                        }
                    }
                    Ok(())
                }
                walk(&rdir, &rdir, &mut rels)?;
                for (rel, content) in rels {
                    let fname = format!("/{}/{}/resources/{}", subdir, name, rel);
                    files.push(FileEntry { name: fname, content, mode: MODE_FILE | default_perms(&rel), is_dir: false });
                }
            }
        }
    }

    // NXL shared libraries: package every `*.nxl` produced at the project root
    // (built by `build_nxl_libs`). A small map preserves the legacy destination
    // names; any other library keeps its own filename. This keeps image
    // packaging in sync with NXL discovery/build instead of a hardcoded list
    // (NeoDOS #586), so adding a library needs no change here.
    let nxl_legacy = [
        ("libneodos.nxl", "fs.nxl"),
        ("libmath.nxl", "math.nxl"),
        ("console.nxl", "console.nxl"),
        ("net.nxl", "net.nxl"),
    ];
    let mut nxl_files: Vec<(String, std::path::PathBuf)> = Vec::new();
    if let Ok(entries) = std::fs::read_dir(root) {
        for entry in entries.flatten() {
            let p = entry.path();
            if p.is_file() && p.extension().map(|e| e == "nxl").unwrap_or(false) {
                if let Some(name) = p.file_name() {
                    nxl_files.push((name.to_string_lossy().to_string(), p));
                }
            }
        }
    }
    nxl_files.sort_by(|a, b| a.0.cmp(&b.0));
    for (name, path) in &nxl_files {
        let dst = nxl_legacy
            .iter()
            .find(|(src, _)| *src == name.as_str())
            .map(|(_, dst)| *dst)
            .unwrap_or(name.as_str());
        let content = std::fs::read(path)?;
        files.push(FileEntry {
            name: format!("/NeoDOS/Libraries/{}", dst),
            content,
            mode: MODE_FILE | PERM_R | PERM_X,
            is_dir: false,
        });
        println!("  NXL packed: /NeoDOS/Libraries/{}", dst);
    }

    // Enabled layouts shipped in /System/Keyboard. Generate all locales with
    // scripts/gen-keyboard-layouts.sh; more are enabled once #709 is fixed.
    let kbd_layouts = &["en-US", "es-ES"];
    for layout_name in kbd_layouts {
        let p = root.join("data/keyboard").join(format!("{}.kbd", layout_name));
        if p.exists() {
            let content = std::fs::read(&p).unwrap_or_default();
            files.push(FileEntry { name: format!("/NeoDOS/System/Keyboard/{}.kbd", layout_name), content, mode: MODE_FILE | PERM_R, is_dir: false });
        }
    }

    // System PSF fonts shipped under /NeoDOS/System/Fonts. The kernel Font
    // Manager reads FontPath/DefaultFont from
    // CurrentControlSet\Services\FontManager and loads every .psf there.
    let fonts_dir = root.join("data").join("fonts");
    if fonts_dir.exists() {
        let mut fonts: Vec<std::path::PathBuf> = std::fs::read_dir(&fonts_dir)
            .map(|entries| {
                entries
                    .flatten()
                    .map(|e| e.path())
                    .filter(|p| {
                        p.is_file()
                            && p.extension()
                                .and_then(|e| e.to_str())
                                .map(|e| e.eq_ignore_ascii_case("psf"))
                                .unwrap_or(false)
                    })
                    .collect()
            })
            .unwrap_or_default();
        fonts.sort();
        for p in &fonts {
            let Some(name) = p.file_name().and_then(|n| n.to_str()) else { continue };
            let content = std::fs::read(p)?;
            files.push(FileEntry {
                name: format!("/NeoDOS/System/Fonts/{}", name),
                content,
                mode: MODE_FILE | PERM_R,
                is_dir: false,
            });
        }
        println!("  Fonts packed: {} file(s)", fonts.len());
    }

    // Curated IANA TZif database (`packages/tzdata/Zoneinfo` is both the
    // baseline image tree and the payload of `org.neodos/tzdata`).
    let zoneinfo_dir = root.join("packages").join("tzdata").join("Zoneinfo");
    if zoneinfo_dir.exists() {
        let mut zones: Vec<(String, Vec<u8>)> = Vec::new();
        collect_zone_files(&zoneinfo_dir, &zoneinfo_dir, &mut zones)?;
        zones.sort_by(|a, b| a.0.cmp(&b.0));
        let count = zones.len();
        for (rel, content) in zones {
            files.push(FileEntry {
                name: format!("/NeoDOS/System/Zoneinfo/{}", rel),
                content,
                mode: MODE_FILE | PERM_R,
                is_dir: false,
            });
        }
        println!("  Zoneinfo packed: {} file(s)", count);
    }

    // Offline NXP packages shipped with the image (pilot: app/locale packs).
    let packages_dir = root.join("data/packages");
    if packages_dir.exists() {
        if let Ok(entries) = std::fs::read_dir(&packages_dir) {
            for entry in entries.flatten() {
                let p = entry.path();
                if !matches!(p.extension().and_then(|e| e.to_str()), Some("nxp") | Some("nxi")) { continue; }
                let Some(name) = p.file_name().and_then(|n| n.to_str()) else { continue; };
                let Ok(content) = std::fs::read(&p) else { continue; };
                files.push(FileEntry {
                    name: format!("/Temp/Packages/{}", name),
                    content,
                    mode: MODE_FILE | PERM_R,
                    is_dir: false,
                });
            }
        }
    }

    let locale_dir = root.join("data/locale");
    if cfg.pack_locale_catalogs && locale_dir.exists() {
        if let Ok(lang_entries) = std::fs::read_dir(&locale_dir) {
            for lang_entry in lang_entries.flatten() {
                let lang_path = lang_entry.path();
                if !lang_path.is_dir() { continue; }
                let lang_name = match lang_path.file_name().and_then(|n| n.to_str()) { Some(n) => n, None => continue };

                // Collect this language's NLTs (sorted) so a leaf overflow is
                // deterministic and rebalanceable.
                let mut nlts: Vec<(String, Vec<u8>)> = Vec::new();
                if let Ok(nlt_entries) = std::fs::read_dir(&lang_path) {
                    for nlt_entry in nlt_entries.flatten() {
                        let p = nlt_entry.path();
                        if p.extension().and_then(|e| e.to_str()) != Some("nlt") { continue; }
                        let content = match std::fs::read(&p) { Ok(c) => c, Err(_) => continue };
                        let fname = match p.file_name().and_then(|n| n.to_str()) { Some(n) => n.to_string(), None => continue };
                        nlts.push((fname, content));
                    }
                }
                nlts.sort_by(|a, b| a.0.cmp(&b.0));

                // A single NE2 leaf holds ~28 NLTs, but a language has ~47.  The
                // i18n loader already consults `{lang}`, then `{lang-only}`, then
                // `en-US`, so distribute the sorted NLTs across the two dirs that
                // language resolves against.  No format or i18n change required,
                // and no NLT is dropped.
                let mut loc_dirs: Vec<String> = vec![lang_name.to_string()];
                if let Some(dash) = lang_name.find('-') {
                    loc_dirs.push(lang_name[..dash].to_string());
                }

                let mut bucket: Vec<(String, Vec<u8>)> = Vec::new();
                let mut bucket_bytes = 8usize; // leaf header
                let mut dir_idx = 0usize;
                for (fname, content) in nlts {
                    let entry_size = 4 + fname.len() + DIRENTRY_SIZE;
                    if bucket_bytes + entry_size > BLOCK_SIZE {
                        push_locale_bucket(&mut files, &loc_dirs, dir_idx, &mut bucket);
                        dir_idx += 1;
                        if dir_idx >= loc_dirs.len() {
                            anyhow::bail!(
                                "NE2 locale '{}' needs more than {} leaves ({} NLTs). \
                                 Multi-block directory support is not implemented.",
                                lang_name, loc_dirs.len(),
                                std::fs::read_dir(&lang_path).map(|d| d.count()).unwrap_or(0)
                            );
                        }
                        bucket_bytes = 8;
                    }
                    bucket_bytes += entry_size;
                    bucket.push((fname, content));
                }
                push_locale_bucket(&mut files, &loc_dirs, dir_idx, &mut bucket);
            }
        }
    }

    // D8: trust anchors for libtls, concatenated as DER.
    match trust_bundle_der() {
        Some(der) => {
            println!("  Trust bundle packed: {} bytes", der.len());
            files.push(FileEntry {
                name: "/NeoDOS/System/config/roots.der".into(),
                content: der,
                mode: MODE_FILE | PERM_R,
                is_dir: false,
            });
        }
        None => eprintln!(
            "  {} no CA bundle found; HTTPS will fail closed (set NEODOS_TRUST_BUNDLE)",
            "[!]".bold().yellow()
        ),
    }

    let nem_dir = format!("/tmp/nem_drivers_{}", std::process::id());
    let boot_drivers = &["ps2mouse", "rtc", "serial"];
    let sys_drivers = &["acpi", "pci", "ata", "ahci", "e1000", "virtio-blk"];
    for nem_name in boot_drivers.iter().chain(sys_drivers) {
        let cat = if boot_drivers.contains(nem_name) { "BOOT" } else { "SYSTEM" };
        let p = Path::new(&nem_dir).join(cat).join(format!("{}.nem", nem_name));
        let fallback = root.join("data").join("nem_bin").join(cat).join(format!("{}.nem", nem_name));
        let path = if p.exists() { &p } else { &fallback };
        if path.exists() {
            let content = std::fs::read(path)?;
            files.push(FileEntry { name: format!("/NeoDOS/System/drivers/{}.nem", nem_name), content, mode: MODE_FILE | PERM_R, is_dir: false });
        }
    }

    Ok(files)
}

pub fn create_esp_image(cfg: &Config) -> Result<std::path::PathBuf> {
    let start = Instant::now();
    println!("{} Creating ESP partition image (FAT32)...", "[*]".bold().cyan());
    let esp_image = cfg.neodos_root.join("tmp_esp.img");
    let bootloader_src = cfg.neodos_root.join("bootloader.efi");
    let kernel_src = cfg.neodos_root.join("kernel.elf");
    let fs_image = cfg.neodos_root.join("data").join("neodos_image.img");

    // The ESP holds the whole NE2 filesystem as `neodos.fs`, plus two
    // preallocated A/B kernel slots (each fixed 16 MiB so neoupdate can
    // overwrite the inactive slot in place via the FAT32 writer).
    const KERNEL_SLOT_BYTES: u64 = 16 * 1024 * 1024;
    let fs_payload = std::fs::metadata(&fs_image).map(|m| m.len()).unwrap_or(0);
    let bootloader_payload = std::fs::metadata(&bootloader_src).map(|m| m.len()).unwrap_or(0);
    let payload_bytes = bootloader_payload + 2 * KERNEL_SLOT_BYTES + 64 + fs_payload;
    let esp_size = esp_size_for_payload(cfg.esp_size_mb, payload_bytes);
    if esp_size > cfg.esp_size_mb {
        println!(
            "  Growing ESP from {} MB to {} MB to fit neodos.fs",
            cfg.esp_size_mb, esp_size
        );
    }

    let esp_path = esp_image.to_string_lossy().to_string();
    run_checked(
        Command::new("dd").args([
            "if=/dev/zero",
            &format!("of={}", esp_image.display()),
            "bs=1M",
            &format!("count={}", esp_size),
        ]),
        "creating the ESP image with dd",
    )?;

    run_checked(
        Command::new("mkfs.fat").args(["-F", "32", &esp_path]),
        "formatting the ESP image with mkfs.fat (install dosfstools)",
    )?;

    if which("mmd").is_some() {
        for dir in &["/EFI", "/EFI/BOOT", "/EFI/NeoDOS"] {
            run_checked(
                Command::new("mmd").args(["-i", &esp_path, dir]),
                &format!("creating {} in the ESP image with mmd", dir),
            )?;
        }

        if bootloader_src.exists() {
            let src = bootloader_src.to_string_lossy().to_string();
            run_checked(
                Command::new("mcopy").args(["-i", &esp_path, &src, "::/EFI/BOOT/BOOTX64.EFI"]),
                "copying bootloader.efi to the ESP image",
            )?;
            run_checked(
                Command::new("mcopy").args(["-i", &esp_path, &src, "::/EFI/NeoDOS/bootloader.efi"]),
                "copying bootloader.efi to the ESP image",
            )?;
        }
        if kernel_src.exists() {
            let kernel = std::fs::read(&kernel_src)?;
            if kernel.len() as u64 > KERNEL_SLOT_BYTES {
                anyhow::bail!(
                    "kernel.elf is {} bytes, exceeds the {} byte A/B slot",
                    kernel.len(),
                    KERNEL_SLOT_BYTES
                );
            }
            let mut slot_data = vec![0u8; KERNEL_SLOT_BYTES as usize];
            slot_data[..kernel.len()].copy_from_slice(&kernel);
            let slot_tmp = cfg.neodos_root.join("tmp_kernel_slot.elf");
            std::fs::write(&slot_tmp, &slot_data)?;
            let src = slot_tmp.to_string_lossy().to_string();
            for dest in ["::/EFI/NeoDOS/kernel.elf", "::/EFI/NeoDOS/kernelb.elf"] {
                run_checked(
                    Command::new("mcopy").args(["-i", &esp_path, &src, dest]),
                    &format!("copying preallocated kernel slot to {dest}"),
                )?;
            }
            let _ = std::fs::remove_file(&slot_tmp);
            let slot_cfg = cfg.neodos_root.join("tmp_slot.cfg");
            let mut state = vec![b'\n'; 64];
            let initial = b"ACTIVE=A\nTRIES=3\n";
            state[..initial.len()].copy_from_slice(initial);
            std::fs::write(&slot_cfg, &state)?;
            let cfg_src = slot_cfg.to_string_lossy().to_string();
            run_checked(
                Command::new("mcopy").args(["-i", &esp_path, &cfg_src, "::/EFI/NeoDOS/slot.cfg"]),
                "copying slot.cfg to the ESP image",
            )?;
            let _ = std::fs::remove_file(&slot_cfg);
        }

        if fs_image.exists() {
            let src = fs_image.to_string_lossy().to_string();
            run_checked(
                Command::new("mcopy").args(["-i", &esp_path, &src, "::/EFI/NeoDOS/neodos.fs"]),
                "copying neodos.fs to the ESP image",
            )?;
        }
        println!("{} Files copied to ESP", "[✓]".bold().green());
    } else {
        eprintln!("  mtools not found; files not copied to ESP image");
        eprintln!("  Install: sudo apt install mtools");
    }

    println!("  Duration: {:.1}s", start.elapsed().as_secs_f64());
    Ok(esp_image)
}

pub fn create_gpt_image(cfg: &Config, esp_image: &Path, neodos_image: &Path, output: &Path) -> Result<()> {
    let start = Instant::now();
    println!("{} Creating unified GPT disk image...", "[*]".bold().cyan());

    let esp_data = std::fs::read(esp_image)?;
    let neodos_data = std::fs::read(neodos_image)?;

    let esp_mb = cfg.esp_size_mb.max((esp_data.len() as f64 / 1_048_576.0).ceil() as u64);
    let neodos_mb = cfg.neodos_size_mb.max((neodos_data.len() as f64 / 1_048_576.0).ceil() as u64);
    let total_mb = esp_mb + neodos_mb + cfg.gpt_padding_mb;

    {
        let f = std::fs::File::create(output)?;
        f.set_len(total_mb * 1024 * 1024)?;
    }

    let esp_start = 2048u64;
    let esp_size_sectors = esp_mb * 1024 * 1024 / SECTOR_SIZE as u64;
    let neodos_start = esp_start + esp_size_sectors;
    let neodos_size_sectors = neodos_mb * 1024 * 1024 / SECTOR_SIZE as u64;

    let sfdisk_input = format!(
        "label: gpt\nstart={}, size={}, type=C12A7328-F81F-11D2-BA4B-00A0C93EC93B\nstart={}, size={}, type=EBD0A0A2-B9E5-4433-87C0-68B6B72699C7\n",
        esp_start, esp_size_sectors, neodos_start, neodos_size_sectors
    );

    let mut result = Command::new("sfdisk")
        .arg(output).stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::piped())
        .spawn().context("sfdisk not found (install util-linux)")?;

    {
        use std::io::Write;
        result.stdin.take().context("sfdisk stdin not available")?.write_all(sfdisk_input.as_bytes())?;
    }

    let sfdisk_output = result.wait_with_output()?;
    if !sfdisk_output.status.success() {
        anyhow::bail!("sfdisk failed: {}", String::from_utf8_lossy(&sfdisk_output.stderr));
    }

    let esp_offset = (esp_start as usize) * SECTOR_SIZE;
    let neodos_offset = (neodos_start as usize) * SECTOR_SIZE;

    use std::io::{Seek, Write};
    let mut disk = std::fs::OpenOptions::new().write(true).open(output)?;
    disk.seek(std::io::SeekFrom::Start(esp_offset as u64))?;
    disk.write_all(&esp_data)?;
    disk.seek(std::io::SeekFrom::Start(neodos_offset as u64))?;
    disk.write_all(&neodos_data)?;

    println!("{} GPT disk image: {} ({:.0} MB)", "[✓]".bold().green(), output.display(), total_mb);
    println!("  Partition 1 (ESP):    LBA {} - {}", esp_start, esp_start + esp_size_sectors - 1);
    println!("  Partition 2 (NeoDOS): LBA {} - {}", neodos_start, neodos_start + neodos_size_sectors - 1);
    println!("  Duration: {:.1}s", start.elapsed().as_secs_f64());
    Ok(())
}

fn ensure_gen_hiv(cfg: &Config) -> Result<()> {
    let gen_hiv_path = cfg.neodos_root.join("tools").join("gen-hiv").join("target").join("release").join("gen-hiv");
    // Always rebuild (cargo is incremental): an existing binary may predate a
    // change to gen-hiv's sources, and silently regenerating the shipped hives
    // with stale code produced an empty SOFTWARE hive after #89 added the NXE
    // signature policy.
    println!("  {} Ensuring gen-hiv is up to date...", "[*]".bold().cyan());
    let status = Command::new("cargo")
        .args(["build", "--release"])
        .current_dir(cfg.neodos_root.join("tools").join("gen-hiv"))
        .status()
        .context("Failed to build gen-hiv")?;
    if !status.success() {
        anyhow::bail!("gen-hiv build failed");
    }
    let _ = gen_hiv_path;
    Ok(())
}

pub fn generate_registry_hive(cfg: &Config, enable_tests: bool, enable_network_test: bool) -> Result<()> {
    println!("{} Generating SYSTEM.HIV registry hive...", "[*]".bold().cyan());
    ensure_gen_hiv(cfg)?;
    let gen_hiv = cfg.neodos_root.join("tools").join("gen-hiv").join("target").join("release").join("gen-hiv");
    let output = cfg.neodos_root.join("data").join("system.hiv");

    let mut cmd = Command::new(&gen_hiv);
    cmd.arg(&output);
    if enable_tests { cmd.arg("--enable-tests"); }
    if enable_network_test { cmd.arg("--enable-network-test"); }
    let status = cmd.status().context("Failed to run gen-hiv")?;

    if !status.success() { anyhow::bail!("Registry hive generation failed"); }
    println!("{} SYSTEM.HIV: {}", "[✓]".bold().green(), output.display());
    Ok(())
}

pub fn generate_software_hive(cfg: &Config) -> Result<()> {
    println!("{} Generating SOFTWARE.HIV registry hive...", "[*]".bold().cyan());
    ensure_gen_hiv(cfg)?;
    let gen_hiv = cfg.neodos_root.join("tools").join("gen-hiv").join("target").join("release").join("gen-hiv");
    let output = cfg.neodos_root.join("data").join("software.hiv");
    let status = Command::new(&gen_hiv)
        .arg(&output)
        .arg("--software")
        .status()
        .context("Failed to run gen-hiv --software")?;
    if !status.success() {
        anyhow::bail!("SOFTWARE hive generation failed");
    }
    println!("{} SOFTWARE.HIV: {}", "[✓]".bold().green(), output.display());
    Ok(())
}

pub fn generate_user_hive(cfg: &Config) -> Result<()> {
    println!("{} Generating USER.HIV registry hive...", "[*]".bold().cyan());
    ensure_gen_hiv(cfg)?;
    let gen_hiv = cfg.neodos_root.join("tools").join("gen-hiv").join("target").join("release").join("gen-hiv");
    let output = cfg.neodos_root.join("data").join("user.hiv");
    let status = Command::new(&gen_hiv)
        .arg(&output)
        .arg("--user")
        .status()
        .context("Failed to run gen-hiv --user")?;
    if !status.success() {
        anyhow::bail!("USER hive generation failed");
    }
    println!("{} USER.HIV: {}", "[✓]".bold().green(), output.display());
    Ok(())
}

pub fn generate_test_hive(cfg: &Config, enable_network_test: bool) -> Result<PathBuf> {
    ensure_gen_hiv(cfg)?;
    let gen_hiv = cfg.neodos_root.join("tools").join("gen-hiv").join("target").join("release").join("gen-hiv");
    let orig = cfg.neodos_root.join("data").join("system.hiv");
    let backup = cfg.neodos_root.join("data").join("system.hiv.bak");

    if orig.exists() { std::fs::copy(&orig, &backup)?; }

    let mut cmd = Command::new(&gen_hiv);
    cmd.arg(&orig).arg("--enable-tests");
    if enable_network_test { cmd.arg("--enable-network-test"); }

    let status = cmd.status().context("Failed to run gen-hiv for test hive")?;
    if !status.success() { anyhow::bail!("Test registry hive generation failed"); }
    println!("{} Test SYSTEM.HIV: {} {}", "[✓]".bold().green(), orig.display(),
        if enable_network_test { "(with network test enabled)" } else { "" });
    Ok(backup)
}

/// Build a SYSTEM hive with tests and the two-boot durability probe enabled
/// (#975). Returns the backup path for `restore_hive`.
pub fn generate_durability_hive(cfg: &Config) -> Result<PathBuf> {
    ensure_gen_hiv(cfg)?;
    let gen_hiv = cfg.neodos_root.join("tools").join("gen-hiv").join("target").join("release").join("gen-hiv");
    let orig = cfg.neodos_root.join("data").join("system.hiv");
    let backup = cfg.neodos_root.join("data").join("system.hiv.bak");
    if orig.exists() { std::fs::copy(&orig, &backup)?; }
    let status = Command::new(&gen_hiv)
        .arg(&orig)
        .arg("--enable-tests")
        .arg("--enable-durability")
        .status()
        .context("Failed to run gen-hiv for the durability hive")?;
    if !status.success() { anyhow::bail!("Durability registry hive generation failed"); }
    println!("{} Durability SYSTEM.HIV: {}", "[✓]".bold().green(), orig.display());
    Ok(backup)
}

/// SYSTEM hive with tests and the new-disk neodisk format probe enabled.
pub fn generate_neodisk_hive(cfg: &Config) -> Result<PathBuf> {
    ensure_gen_hiv(cfg)?;
    let gen_hiv = cfg.neodos_root.join("tools").join("gen-hiv").join("target").join("release").join("gen-hiv");
    let orig = cfg.neodos_root.join("data").join("system.hiv");
    let backup = cfg.neodos_root.join("data").join("system.hiv.bak");
    if orig.exists() { std::fs::copy(&orig, &backup)?; }
    let status = Command::new(&gen_hiv)
        .arg(&orig)
        .arg("--enable-tests")
        .arg("--enable-neodisk-test")
        .status()
        .context("Failed to run gen-hiv for the neodisk format hive")?;
    if !status.success() { anyhow::bail!("Neodisk format registry hive generation failed"); }
    println!("{} Neodisk format SYSTEM.HIV: {}", "[✓]".bold().green(), orig.display());
    Ok(backup)
}

pub fn restore_hive(cfg: &Config) -> Result<()> {
    let orig = cfg.neodos_root.join("data").join("system.hiv");
    let backup = cfg.neodos_root.join("data").join("system.hiv.bak");
    if backup.exists() {
        std::fs::copy(&backup, &orig)?;
        let _ = std::fs::remove_file(&backup);
    }
    Ok(())
}

/// ESP size in MB: the configured size, grown when the FAT32 payload (the
/// whole NE2 filesystem plus bootloader/kernel) would not fit.
fn esp_size_for_payload(configured_mb: u64, payload_bytes: u64) -> u64 {
    configured_mb.max(payload_bytes.div_ceil(1_048_576) + 8)
}

/// Run an external command and fail when it exits unsuccessfully. `status()`
/// only reports spawn errors, so a failing `dd`/`mkfs.fat`/`mcopy` used to be
/// treated as success and produced a corrupt or non-bootable image.
fn run_checked(cmd: &mut Command, what: &str) -> Result<()> {
    let output = cmd
        .output()
        .with_context(|| format!("Failed: {}", what))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let stdout = String::from_utf8_lossy(&output.stdout);
        let detail = if stderr.trim().is_empty() {
            stdout.trim()
        } else {
            stderr.trim()
        };
        anyhow::bail!("Failed: {} ({:?}): {}", what, output.status, detail);
    }
    Ok(())
}

fn which(cmd: &str) -> Option<std::path::PathBuf> {
    std::env::var_os("PATH").and_then(|paths| {
        for dir in std::env::split_paths(&paths) {
            let full = dir.join(cmd);
            if full.is_file() { return Some(full); }
        }
        None
    })
}

fn fmt_size(size: u64) -> String {
    const UNITS: &[&str] = &["B", "KB", "MB", "GB"];
    let mut s = size as f64;
    for unit in UNITS {
        if s < 1024.0 { return format!("{:.1} {}", s, unit); }
        s /= 1024.0;
    }
    format!("{:.2} GB", s)
}

#[cfg(test)]
mod tests {
    use super::*;

    const LEAF_HEADER: usize = 8; // u16 type + u16 count + u32 crc

    fn entry(key: &str) -> (Vec<u8>, Vec<u8>) {
        (key.as_bytes().to_vec(), vec![0u8; DIRENTRY_SIZE])
    }

    #[test]
    fn direntry_reserves_security_and_xattr_padding() {
        // The kernel DirEntryV2 stores `security_id` at 112..116 and
        // `xattr_lba` at 116..120 (previously padding). The host builder must
        // leave them zero so new image entries mean "default DACL/no xattrs".
        let entry = make_direntry("A.TXT", 0x80, 0, 0, 0, &[], 0).unwrap();
        assert_eq!(entry.len(), DIRENTRY_SIZE);
        assert_eq!(&entry[112..120], &[0u8; 8]);
    }

    /// Walk the serialized entries of a leaf and return their keys.
    /// Panics if any field runs past the block boundary.
    fn parse_leaf_keys(leaf: &[u8]) -> Vec<Vec<u8>> {
        let count = u16::from_le_bytes([leaf[2], leaf[3]]) as usize;
        let mut off = LEAF_HEADER;
        let mut keys = Vec::new();
        for _ in 0..count {
            assert!(off + 2 <= BLOCK_SIZE, "key_len out of bounds");
            let kl = u16::from_le_bytes([leaf[off], leaf[off + 1]]) as usize;
            off += 2;
            assert!(off + kl <= BLOCK_SIZE, "key out of bounds");
            let key = leaf[off..off + kl].to_vec();
            off += kl;
            assert!(off + 2 <= BLOCK_SIZE, "val_len out of bounds");
            let vl = u16::from_le_bytes([leaf[off], leaf[off + 1]]) as usize;
            off += 2;
            assert!(off + vl <= BLOCK_SIZE, "value out of bounds");
            off += vl;
            keys.push(key);
        }
        keys
    }

    #[test]
    fn leaf_exactly_at_capacity_declares_serialized_count() {
        // Fixed 8-byte keys + 128-byte values => 140 bytes per entry.
        let per_entry = 4 + 8 + DIRENTRY_SIZE;
        let capacity = (BLOCK_SIZE - LEAF_HEADER) / per_entry;
        let entries: Vec<_> = (0..capacity)
            .map(|i| entry(&format!("n{:07}", i)))
            .collect();
        let leaf = make_btree_leaf("/Programs", &entries).expect("leaf at capacity must fit");
        let declared = u16::from_le_bytes([leaf[2], leaf[3]]) as usize;
        assert_eq!(declared, capacity);
        assert_eq!(parse_leaf_keys(&leaf).len(), capacity);
    }

    #[test]
    fn leaf_over_capacity_fails_explicitly() {
        let per_entry = 4 + 8 + DIRENTRY_SIZE;
        let capacity = (BLOCK_SIZE - LEAF_HEADER) / per_entry;
        let entries: Vec<_> = (0..capacity + 1)
            .map(|i| entry(&format!("n{:07}", i)))
            .collect();
        let err = make_btree_leaf("/Programs", &entries).unwrap_err();
        let msg = format!("{}", err);
        assert!(msg.contains("/Programs"), "error should name the directory: {msg}");
        assert!(msg.contains("overflow"), "error should mention overflow: {msg}");
    }

    #[test]
    fn leaf_never_declares_more_than_serialized() {
        // Mixed key sizes: every accepted leaf must be internally consistent.
        let entries: Vec<_> = (0..25)
            .map(|i| entry(&format!("file{:02}.nxe", i)))
            .collect();
        let leaf = make_btree_leaf("/Mixed", &entries).expect("25 small entries fit");
        let declared = u16::from_le_bytes([leaf[2], leaf[3]]) as usize;
        let parsed = parse_leaf_keys(&leaf);
        assert_eq!(declared, parsed.len());
        assert_eq!(declared, entries.len());
    }

    #[test]
    fn direntry_name_max_roundtrip() {
        let name = "n".repeat(NAME_MAX);
        let d = make_direntry(&name, MODE_FILE, 0, 0, 0, &[], 0).unwrap();
        assert_eq!(d[0] as usize, NAME_MAX);
        assert_eq!(&d[1..=NAME_MAX], name.as_bytes());
    }

    #[test]
    fn direntry_rejects_name_over_max() {
        // NeoDOS #759: the B-tree key was the full name while the stored name
        // was truncated to 48 bytes. The builder must fail, never truncate.
        let name = "n".repeat(NAME_MAX + 1);
        let err = make_direntry(&name, MODE_FILE, 0, 0, 0, &[], 0).unwrap_err();
        let msg = format!("{}", err);
        assert!(msg.contains("maximum is 48"), "unexpected error: {msg}");
    }

    #[test]
    fn direntry_stores_content_checksum() {
        let content = b"hello, checksum";
        let checksum = crc32(content);
        let d = make_direntry("A.TXT", MODE_FILE, content.len() as u64, 0, 0, content, checksum).unwrap();
        let stored = u32::from_le_bytes([d[91], d[92], d[93], d[94]]);
        assert_eq!(stored, checksum);
        assert_eq!(stored, crc32(content));
    }

    #[test]
    fn plan_freelist_empty() {
        let (nodes, regions) = plan_freelist(Vec::new(), 1).unwrap();
        assert!(nodes.is_empty());
        assert!(regions.is_empty());
    }

    #[test]
    fn plan_freelist_single_node_is_unchanged() {
        let (nodes, regions) = plan_freelist(vec![(560, 25040)], 1).unwrap();
        assert_eq!(nodes, vec![1]);
        assert_eq!(regions, vec![(560, 25040)]);
    }

    #[test]
    fn plan_freelist_chains_when_more_than_one_node_needed() {
        let mut regions = Vec::new();
        let mut b = 2u64;
        for _ in 0..400 {
            regions.push((b, 1));
            b += 2;
        }
        let (nodes, adjusted) = plan_freelist(regions, 1).unwrap();
        assert_eq!(nodes, vec![1, 2]);
        assert_eq!(adjusted[0], (4, 1));
        assert_eq!(adjusted.len(), 399);
    }

    #[test]
    fn plan_freelist_fails_without_room_for_chain() {
        let mut regions = Vec::new();
        let mut b = 2u64;
        for _ in 0..400 {
            regions.push((b, 0));
            b += 2;
        }
        assert!(plan_freelist(regions, 1).is_err());
    }

    #[test]
    fn dir_nodes_single_leaf() {
        let entries: Vec<(Vec<u8>, Vec<u8>)> = (0..5)
            .map(|i| (format!("f{}", i).into_bytes(), vec![0u8; 128]))
            .collect();
        assert_eq!(leaf_chunks_of(&entries).len(), 1);
        let nodes = build_dir_nodes(&entries, &[10]).unwrap();
        assert_eq!(nodes.len(), 1);
        assert_eq!(u16::from_le_bytes([nodes[0][0], nodes[0][1]]), 1); // leaf
        assert_eq!(parse_leaf_keys(&nodes[0]).len(), 5);
    }

    #[test]
    fn dir_nodes_multi_leaf() {
        // 60 entries x ~140 B > 4 KB leaf -> multiple leaves + internal node.
        let entries: Vec<(Vec<u8>, Vec<u8>)> = (0..60)
            .map(|i| (format!("f{:03}", i).into_bytes(), vec![0u8; 128]))
            .collect();
        let chunks = leaf_chunks_of(&entries);
        assert!(chunks.len() >= 2, "expected multiple leaves, got {}", chunks.len());
        let lbas: Vec<u64> = (10..10 + chunks.len() as u64 + 1).collect();
        let nodes = build_dir_nodes(&entries, &lbas).unwrap();
        assert_eq!(nodes.len(), chunks.len() + 1);
        // Internal node is last and has one entry per leaf.
        let internal = &nodes[nodes.len() - 1];
        assert_eq!(u16::from_le_bytes([internal[0], internal[1]]), 0); // internal
        let ikeys = parse_leaf_keys(internal);
        assert_eq!(ikeys.len(), chunks.len());
        assert!(ikeys[0].is_empty());
        // Leaves hold all 60 keys in order.
        let mut all = Vec::new();
        for node in nodes.iter().take(chunks.len()) {
            all.extend(parse_leaf_keys(node));
        }
        assert_eq!(all.len(), 60);
        let mut sorted = all.clone();
        sorted.sort();
        assert_eq!(all, sorted);
    }

    #[test]
    fn run_checked_surfaces_failed_commands() {
        let err = run_checked(
            Command::new("sh").args(["-c", "echo boom >&2; exit 7"]),
            "running a failing command",
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("Failed: running a failing command"));
        assert!(err.contains("boom"));
    }

    #[test]
    fn run_checked_accepts_successful_commands() {
        run_checked(&mut Command::new("true"), "running true").unwrap();
    }

    #[test]
    fn esp_grows_to_fit_the_filesystem_payload() {
        assert_eq!(esp_size_for_payload(100, 100 * 1_048_576), 108);
        assert_eq!(esp_size_for_payload(100, 10 * 1_048_576), 100);
        assert_eq!(esp_size_for_payload(128, 100 * 1_048_576), 128);
    }
}

#[cfg(test)]
mod trust_bundle_tests {
    use super::{base64_decode, count_certificates};

    #[test]
    fn base64_decodes_with_and_without_padding() {
        assert_eq!(base64_decode(b"TWFu"), b"Man");
        assert_eq!(base64_decode(b"TWE="), b"Ma");
        assert_eq!(base64_decode(b"TQ=="), b"M");
        assert_eq!(base64_decode(b""), b"");
    }

    #[test]
    fn counts_concatenated_der_structures() {
        // Two SEQUENCEs (long- and short-form lengths) then junk.
        let der = [
            0x30, 0x02, 0x05, 0x00, // SEQUENCE, len 2
            0x30, 0x81, 0x02, 0x05, 0x00, // SEQUENCE, long form len 2
            0xff, 0xff,
        ];
        assert_eq!(count_certificates(&der), 2);
        assert_eq!(count_certificates(&[]), 0);
        assert_eq!(count_certificates(&[0x30]), 0);
    }
}
