//! NXE metadata (`.note.neodos`) generation.
//!
//! Every NXE carries an ELF note with product information that the kernel
//! loader ignores and host tools (`nxeinfo`, `nxverify`) display. The note is
//! generated from the crate's `Cargo.toml` instead of hand-maintained
//! constants: `[package]` supplies name, version, description, authors and
//! license, `[dependencies]` supplies the dependency list, and
//! `[package.metadata.nxe]` overrides any field or adds subsystem, flags,
//! language and minimum kernel.
//!
//! The blob is deterministic: fields are emitted in ascending tag order and no
//! build timestamp is written.
//!
//! Format reference: `docs/userland/nxe-format.md` (NeoDOS).

use anyhow::{anyhow, bail, Context, Result};
use std::path::{Path, PathBuf};

/// Note name stored in the ELF note header (`namesz = 7`, NUL terminated and
/// padded to 8 bytes). Existing tools (`nxeinfo`) match `"NeoDOS\0"`.
pub const NOTE_NAME: &[u8] = b"NeoDOS\0";
/// `NT_NEODOS_META`, the only note type the ecosystem defines.
pub const NOTE_TYPE: u32 = 1;
/// ELF section that holds the note.
pub const NOTE_SECTION: &str = ".note.neodos";

pub const TAG_PRODUCT_NAME: u16 = 0x0001;
pub const TAG_PRODUCT_VER: u16 = 0x0002;
pub const TAG_FILE_VERSION: u16 = 0x0003;
pub const TAG_DESCRIPTION: u16 = 0x0004;
pub const TAG_AUTHOR: u16 = 0x0005;
pub const TAG_LICENSE: u16 = 0x0006;
pub const TAG_ARCH: u16 = 0x0007;
pub const TAG_SUBSYSTEM: u16 = 0x0008;
pub const TAG_LANGUAGE: u16 = 0x0009;
pub const TAG_MIN_KERNEL: u16 = 0x000A;
pub const TAG_DEPENDENCIES: u16 = 0x000B;
pub const TAG_RES_DIR: u16 = 0x000C;
pub const TAG_MANIFEST_FLAGS: u16 = 0x000D;
pub const TAG_ORIGINAL_FILENAME: u16 = 0x000E;
/// Application icon blob (48x48 32-bpp ICO), embedded in the NXE metadata.
pub const TAG_ICON: u16 = 0x0012;
/// Maximum accepted icon payload (keeps the ELF note bounded).
pub const MAX_ICON_BYTES: usize = 64 * 1024;

pub const SUBSYSTEM_NATIVE: u32 = 0;
pub const SUBSYSTEM_CONSOLE: u32 = 1;
pub const SUBSYSTEM_GUI: u32 = 2;

/// Manifest flags accepted inside `[package.metadata.nxe]`.
const FLAG_CORE: u32 = 1 << 0;
const FLAG_BOOT: u32 = 1 << 1;
const FLAG_NOASLR: u32 = 1 << 2;
const FLAG_SINGLETON: u32 = 1 << 3;

/// Fields of the `.note.neodos` metadata block.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NxeMetadata {
    pub product_name: String,
    pub product_version: String,
    pub file_version: String,
    pub description: Option<String>,
    pub author: Option<String>,
    pub license: Option<String>,
    pub arch: Option<String>,
    pub subsystem: u32,
    pub language: Option<String>,
    pub min_kernel: Option<String>,
    pub dependencies: Option<String>,
    pub resource_dir: Option<String>,
    pub manifest_flags: Option<u32>,
    pub original_filename: Option<String>,
    pub icon: Option<Vec<u8>>,
}

impl NxeMetadata {
    /// Encode the metadata block (TLV entries, ascending tag order).
    pub fn encode_desc(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(128);
        put_str(&mut out, TAG_PRODUCT_NAME, &self.product_name);
        put_str(&mut out, TAG_PRODUCT_VER, &self.product_version);
        put_str(&mut out, TAG_FILE_VERSION, &self.file_version);
        put_opt_str(&mut out, TAG_DESCRIPTION, self.description.as_deref());
        put_opt_str(&mut out, TAG_AUTHOR, self.author.as_deref());
        put_opt_str(&mut out, TAG_LICENSE, self.license.as_deref());
        put_opt_str(&mut out, TAG_ARCH, self.arch.as_deref());
        put_u32(&mut out, TAG_SUBSYSTEM, self.subsystem);
        put_opt_str(&mut out, TAG_LANGUAGE, self.language.as_deref());
        put_opt_str(&mut out, TAG_MIN_KERNEL, self.min_kernel.as_deref());
        put_opt_str(&mut out, TAG_DEPENDENCIES, self.dependencies.as_deref());
        put_opt_str(&mut out, TAG_RES_DIR, self.resource_dir.as_deref());
        if let Some(flags) = self.manifest_flags.filter(|f| *f != 0) {
            put_u32(&mut out, TAG_MANIFEST_FLAGS, flags);
        }
        put_opt_str(
            &mut out,
            TAG_ORIGINAL_FILENAME,
            self.original_filename.as_deref(),
        );
        if let Some(icon) = &self.icon {
            put_blob(&mut out, TAG_ICON, icon);
        }
        out
    }

    /// Encode the complete ELF note (header + metadata block).
    pub fn note_blob(&self) -> Vec<u8> {
        note_blob(&self.encode_desc())
    }
}

/// A parsed manifest plus whether generation is enabled.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NxeManifest {
    pub metadata: NxeMetadata,
    /// `[package.metadata.nxe] enabled = false` disables injection.
    pub enabled: bool,
}

/// Parse a crate directory or `Cargo.toml` path.
pub fn parse_manifest(path: &Path, default_arch: &str) -> Result<NxeManifest> {
    let manifest_path = resolve_manifest_path(path);
    let text = std::fs::read_to_string(&manifest_path)
        .with_context(|| format!("cannot read {}", manifest_path.display()))?;
    let base_dir = manifest_path.parent();
    parse_manifest_inner(
        &text,
        &manifest_path.display().to_string(),
        default_arch,
        base_dir,
    )
}

pub fn resolve_manifest_path(path: &Path) -> PathBuf {
    if path.is_dir() {
        path.join("Cargo.toml")
    } else {
        path.to_path_buf()
    }
}

/// Parse `Cargo.toml` text. `source` is only used in error messages.
#[cfg(test)]
pub fn parse_manifest_str(text: &str, source: &str, default_arch: &str) -> Result<NxeManifest> {
    parse_manifest_inner(text, source, default_arch, None)
}

fn parse_manifest_inner(
    text: &str,
    source: &str,
    default_arch: &str,
    base_dir: Option<&Path>,
) -> Result<NxeManifest> {
    let doc: toml::Value =
        toml::from_str(text).with_context(|| format!("{source}: invalid TOML"))?;
    let package = doc
        .get("package")
        .and_then(|p| p.as_table())
        .ok_or_else(|| anyhow!("{source}: missing [package] table"))?;

    let name = package
        .get("name")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .ok_or_else(|| {
            anyhow!("{source}: package.name is required and must be a non-empty string")
        })?;
    validate_name(name, source)?;

    let version = package
        .get("version")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .ok_or_else(|| {
            anyhow!("{source}: package.version is required and must be a non-empty string")
        })?;
    validate_version(version, "package.version", source)?;

    let custom = match doc
        .get("package")
        .and_then(|p| p.get("metadata"))
        .and_then(|m| m.get("nxe"))
    {
        Some(v) => Some(
            v.as_table()
                .ok_or_else(|| anyhow!("{source}: [package.metadata.nxe] must be a table"))?,
        ),
        None => None,
    };

    let mut enabled = true;
    let mut product_name = None;
    let mut product_version = None;
    let mut file_version = None;
    let mut description = package
        .get("description")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let mut author = package
        .get("authors")
        .and_then(|v| v.as_array())
        .map(|authors| {
            authors
                .iter()
                .filter_map(|a| a.as_str())
                .map(str::trim)
                .filter(|a| !a.is_empty())
                .collect::<Vec<_>>()
                .join("; ")
        })
        .filter(|a| !a.is_empty());
    let mut license = package
        .get("license")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let mut arch = Some(default_arch.to_string()).filter(|a| !a.is_empty());
    let mut subsystem = SUBSYSTEM_CONSOLE;
    let mut language = None;
    let mut min_kernel = None;
    let mut dependencies: Option<String> = None;
    let mut resource_dir = None;
    let mut manifest_flags: Option<u32> = None;
    let mut original_filename = Some(format!("{name}.NXE"));
    let mut icon: Option<Vec<u8>> = None;

    if let Some(custom) = custom {
        for (raw_key, value) in custom {
            let key = raw_key.replace('_', "-");
            let key_l = key.as_str();
            match key_l {
                "enabled" => enabled = as_bool(value, raw_key, source)?,
                "product-name" => product_name = Some(as_string(value, raw_key, source)?),
                "product-version" => {
                    let v = as_string(value, raw_key, source)?;
                    validate_version(&v, raw_key, source)?;
                    product_version = Some(v);
                }
                "file-version" => {
                    let v = as_string(value, raw_key, source)?;
                    validate_version(&v, raw_key, source)?;
                    file_version = Some(v);
                }
                "description" => description = Some(as_string(value, raw_key, source)?),
                "author" => author = Some(as_string(value, raw_key, source)?),
                "license" => license = Some(as_string(value, raw_key, source)?),
                "arch" => arch = Some(as_string(value, raw_key, source)?),
                "subsystem" => subsystem = parse_subsystem(value, raw_key, source)?,
                "language" => language = Some(as_string(value, raw_key, source)?),
                "min-kernel" => {
                    let v = as_string(value, raw_key, source)?;
                    validate_version(&v, raw_key, source)?;
                    min_kernel = Some(v);
                }
                "dependencies" => {
                    dependencies = Some(parse_string_list(value, raw_key, source)?.join(";"))
                }
                "resource-dir" => resource_dir = Some(as_string(value, raw_key, source)?),
                "manifest-flags" => manifest_flags = Some(parse_flags(value, raw_key, source)?),
                "original-filename" => original_filename = Some(as_string(value, raw_key, source)?),
                "icon" => {
                    let rel = as_string(value, raw_key, source)?;
                    let base = base_dir.ok_or_else(|| {
                        anyhow!("{source}: [package.metadata.nxe] icon requires a manifest directory")
                    })?;
                    let icon_path = base.join(&rel);
                    let data = std::fs::read(&icon_path).with_context(|| {
                        format!("{source}: cannot read icon {}", icon_path.display())
                    })?;
                    if data.is_empty() || data.len() > MAX_ICON_BYTES {
                        bail!(
                            "{source}: [package.metadata.nxe] icon must be 1..={} bytes",
                            MAX_ICON_BYTES
                        );
                    }
                    icon = Some(data);
                }
                other => bail!(
                    "{source}: unknown [package.metadata.nxe] key \"{other}\"; allowed keys: \
                     enabled, product-name, product-version, file-version, description, author, \
                     license, arch, subsystem, language, min-kernel, dependencies, resource-dir, \
                     manifest-flags, original-filename, icon"
                ),
            }
        }
    }

    // Dependencies: an explicit `[package.metadata.nxe]` list wins. Otherwise
    // list the crate's normal dependencies, sorted, so the note is stable.
    if dependencies.is_none() {
        let deps: Vec<String> = doc
            .get("dependencies")
            .and_then(|v| v.as_table())
            .map(|t| t.keys().cloned().collect())
            .unwrap_or_default();
        let mut deps = deps;
        deps.sort();
        if !deps.is_empty() {
            dependencies = Some(deps.join(";"));
        }
    }

    let metadata = NxeMetadata {
        product_name: product_name.unwrap_or_else(|| name.to_string()),
        product_version: product_version.unwrap_or_else(|| version.to_string()),
        file_version: file_version.unwrap_or_else(|| version.to_string()),
        description,
        author,
        license,
        arch,
        subsystem,
        language,
        min_kernel,
        dependencies,
        resource_dir,
        manifest_flags,
        original_filename,
        icon,
    };
    if let Some(icon) = &metadata.icon {
        if icon.is_empty() || icon.len() > MAX_ICON_BYTES || icon.len() > u16::MAX as usize {
            bail!("{source}: icon payload is too large to encode");
        }
    }
    validate_field_lengths(&metadata, source)?;
    Ok(NxeManifest { metadata, enabled })
}

fn validate_name(name: &str, source: &str) -> Result<()> {
    if name.len() > 64 {
        bail!("{source}: package.name \"{name}\" is longer than 64 bytes");
    }
    if name.bytes().any(|b| b.is_ascii_whitespace() || b < 0x20) {
        bail!(
            "{source}: package.name \"{name}\" must not contain whitespace or control characters"
        );
    }
    Ok(())
}

/// Cargo requires `MAJOR.MINOR.PATCH`; pre-release/build suffixes are allowed.
fn validate_version(value: &str, field: &str, source: &str) -> Result<()> {
    let core = value.split(['-', '+']).next().unwrap_or("");
    let parts: Vec<&str> = core.split('.').collect();
    let numeric = parts
        .iter()
        .all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()));
    if parts.len() != 3 || !numeric {
        bail!("{source}: {field} \"{value}\" is not a valid version (expected MAJOR.MINOR.PATCH)");
    }
    if value
        .split_once(['-', '+'])
        .is_some_and(|(_, suffix)| suffix.is_empty())
    {
        bail!("{source}: {field} \"{value}\" has an empty pre-release/build suffix");
    }
    Ok(())
}

fn validate_field_lengths(meta: &NxeMetadata, source: &str) -> Result<()> {
    let strings: [(&str, Option<&String>); 12] = [
        ("product name", Some(&meta.product_name)),
        ("product version", Some(&meta.product_version)),
        ("file version", Some(&meta.file_version)),
        ("description", meta.description.as_ref()),
        ("author", meta.author.as_ref()),
        ("license", meta.license.as_ref()),
        ("arch", meta.arch.as_ref()),
        ("language", meta.language.as_ref()),
        ("min kernel", meta.min_kernel.as_ref()),
        ("dependencies", meta.dependencies.as_ref()),
        ("resource dir", meta.resource_dir.as_ref()),
        ("original filename", meta.original_filename.as_ref()),
    ];
    for (label, value) in strings {
        if let Some(value) = value {
            if value.len() > u16::MAX as usize {
                bail!("{source}: {label} is longer than 65535 bytes and cannot be encoded");
            }
            if value.bytes().any(|b| b < 0x20) {
                bail!("{source}: {label} contains control characters");
            }
        }
    }
    Ok(())
}

fn as_string(value: &toml::Value, key: &str, source: &str) -> Result<String> {
    value
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .ok_or_else(|| anyhow!("{source}: [package.metadata.nxe] {key} must be a non-empty string"))
}

fn as_bool(value: &toml::Value, key: &str, source: &str) -> Result<bool> {
    value
        .as_bool()
        .ok_or_else(|| anyhow!("{source}: [package.metadata.nxe] {key} must be a boolean"))
}

fn parse_string_list(value: &toml::Value, key: &str, source: &str) -> Result<Vec<String>> {
    if let Some(s) = value.as_str() {
        return Ok(vec![s.trim().to_string()]);
    }
    let array = value.as_array().ok_or_else(|| {
        anyhow!("{source}: [package.metadata.nxe] {key} must be a string or an array of strings")
    })?;
    let mut items = Vec::with_capacity(array.len());
    for item in array {
        let s = item
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                anyhow!("{source}: [package.metadata.nxe] {key} entries must be non-empty strings")
            })?;
        items.push(s.to_string());
    }
    Ok(items)
}

fn parse_subsystem(value: &toml::Value, key: &str, source: &str) -> Result<u32> {
    if let Some(s) = value.as_str() {
        return match s.trim().to_ascii_lowercase().as_str() {
            "native" => Ok(SUBSYSTEM_NATIVE),
            "console" => Ok(SUBSYSTEM_CONSOLE),
            "gui" => Ok(SUBSYSTEM_GUI),
            other => bail!(
                "{source}: [package.metadata.nxe] {key} \"{other}\" is invalid (use native, console or gui)"
            ),
        };
    }
    if let Some(n) = value.as_integer() {
        if (0..=2).contains(&n) {
            return Ok(n as u32);
        }
    }
    bail!("{source}: [package.metadata.nxe] {key} must be native, console, gui or 0..2")
}

fn parse_flags(value: &toml::Value, key: &str, source: &str) -> Result<u32> {
    if let Some(n) = value.as_integer() {
        if (0..=u32::MAX as i64).contains(&n) {
            return Ok(n as u32);
        }
        bail!("{source}: [package.metadata.nxe] {key} {n} does not fit in u32");
    }
    let names = parse_string_list(value, key, source)?;
    let mut flags = 0u32;
    for name in names {
        let bit = match name.to_ascii_lowercase().as_str() {
            "core" => FLAG_CORE,
            "boot" => FLAG_BOOT,
            "noaslr" => FLAG_NOASLR,
            "singleton" => FLAG_SINGLETON,
            other => bail!(
                "{source}: [package.metadata.nxe] {key} \"{other}\" is invalid (use core, boot, noaslr, singleton)"
            ),
        };
        flags |= bit;
    }
    Ok(flags)
}

fn put_str(out: &mut Vec<u8>, tag: u16, value: &str) {
    debug_assert!(value.len() <= u16::MAX as usize);
    out.extend_from_slice(&tag.to_le_bytes());
    out.extend_from_slice(&(value.len() as u16).to_le_bytes());
    out.extend_from_slice(value.as_bytes());
}

fn put_opt_str(out: &mut Vec<u8>, tag: u16, value: Option<&str>) {
    if let Some(value) = value.filter(|v| !v.is_empty()) {
        put_str(out, tag, value);
    }
}

fn put_u32(out: &mut Vec<u8>, tag: u16, value: u32) {
    out.extend_from_slice(&tag.to_le_bytes());
    out.extend_from_slice(&4u16.to_le_bytes());
    out.extend_from_slice(&value.to_le_bytes());
}

fn put_blob(out: &mut Vec<u8>, tag: u16, value: &[u8]) {
    debug_assert!(value.len() <= u16::MAX as usize);
    out.extend_from_slice(&tag.to_le_bytes());
    out.extend_from_slice(&(value.len() as u16).to_le_bytes());
    out.extend_from_slice(value);
}

/// Build the complete ELF note: header, name and metadata block.
///
/// `namesz = 8` (two NUL bytes), `type = 1`, name `NeoDOS\0\0`; the descriptor
/// is padded to 4 bytes so the note stays aligned when concatenated.
pub fn note_blob(desc: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(20 + desc.len() + 3);
    out.extend_from_slice(&(NOTE_NAME.len() as u32).to_le_bytes());
    out.extend_from_slice(&(desc.len() as u32).to_le_bytes());
    out.extend_from_slice(&NOTE_TYPE.to_le_bytes());
    out.extend_from_slice(NOTE_NAME);
    while out.len() % 4 != 0 {
        out.push(0);
    }
    out.extend_from_slice(desc);
    while out.len() % 4 != 0 {
        out.push(0);
    }
    out
}

// ---------------------------------------------------------------------------
// ELF injection
// ---------------------------------------------------------------------------

/// Result of injecting a note into an ELF file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Injection {
    /// The ELF had no NeoDOS note and one was added.
    Added,
    /// A note with identical size existed and its descriptor was replaced.
    Replaced,
    /// The ELF already carries this exact note.
    Unchanged,
}

impl std::fmt::Display for Injection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Injection::Added => write!(f, "added"),
            Injection::Replaced => write!(f, "replaced"),
            Injection::Unchanged => write!(f, "unchanged"),
        }
    }
}

/// Inject (or refresh) the `.note.neodos` metadata note in `path`.
///
/// The operation is idempotent: injecting the same descriptor twice leaves the
/// file byte-identical. A pre-existing note with a different descriptor is only
/// rewritten in place when the size matches; otherwise the error tells the
/// caller to regenerate the binary (avoids two competing notes).
pub fn inject_note(path: &Path, desc: &[u8]) -> Result<Injection> {
    let data = std::fs::read(path).with_context(|| format!("cannot read {}", path.display()))?;
    let (outcome, bytes) = match inject_note_bytes(&data, desc)
        .with_context(|| format!("cannot inject metadata into {}", path.display()))?
    {
        Outcome::Unchanged => return Ok(Injection::Unchanged),
        other => other.into_parts(),
    };
    std::fs::write(path, &bytes).with_context(|| format!("cannot write {}", path.display()))?;
    Ok(outcome)
}

#[derive(Debug)]
enum Outcome {
    Added(Vec<u8>),
    Replaced(Vec<u8>),
    Unchanged,
}

impl Outcome {
    fn into_parts(self) -> (Injection, Vec<u8>) {
        match self {
            Outcome::Added(bytes) => (Injection::Added, bytes),
            Outcome::Replaced(bytes) => (Injection::Replaced, bytes),
            Outcome::Unchanged => unreachable!(),
        }
    }
}

const EHDR_SIZE: usize = 64;
const PHDR_SIZE: usize = 56;
const SHDR_SIZE: usize = 64;
const PT_NOTE: u32 = 4;
const SHT_NOTE: u32 = 7;
const SHT_NOBITS: u32 = 8;
const PF_R: u32 = 4;

fn inject_note_bytes(orig: &[u8], desc: &[u8]) -> Result<Outcome> {
    if orig.len() < EHDR_SIZE {
        bail!(
            "file is too small to be an ELF64 executable ({} bytes)",
            orig.len()
        );
    }
    if &orig[0..4] != b"\x7fELF" {
        bail!("not an ELF file (bad magic)");
    }
    if orig[4] != 2 {
        bail!(
            "only ELF64 files are supported (e_ident[EI_CLASS] = {})",
            orig[4]
        );
    }
    if orig[5] != 1 {
        bail!(
            "only little-endian ELF files are supported (e_ident[EI_DATA] = {})",
            orig[5]
        );
    }

    let e_phoff = rd_u64(orig, 32) as usize;
    let e_shoff = rd_u64(orig, 40) as usize;
    let e_phentsize = rd_u16(orig, 54) as usize;
    let e_phnum = rd_u16(orig, 56) as usize;
    let e_shentsize = rd_u16(orig, 58) as usize;
    let e_shnum = rd_u16(orig, 60) as usize;
    let e_shstrndx = rd_u16(orig, 62) as usize;

    if e_phentsize != PHDR_SIZE || e_shentsize != SHDR_SIZE {
        bail!(
            "unsupported ELF layout (phentsize {e_phentsize}, shentsize {e_shentsize}; expected {PHDR_SIZE}/{SHDR_SIZE})"
        );
    }
    if e_shnum == 0 {
        bail!("ELF has no section headers; cannot add {NOTE_SECTION}");
    }
    if e_shstrndx >= e_shnum {
        bail!("ELF has an invalid section-name table index ({e_shstrndx})");
    }
    need(orig, e_phoff, e_phnum * PHDR_SIZE, "program header table")?;
    need(orig, e_shoff, e_shnum * SHDR_SIZE, "section header table")?;

    let shstr = read_section(orig, e_shoff, e_shstrndx)?;
    need(orig, shstr.offset, shstr.size, "section-name table")?;

    let sections = (0..e_shnum)
        .map(|i| read_section(orig, e_shoff, i))
        .collect::<Result<Vec<_>>>()?;

    // Escape hatch: a note emitted by a crate's build.rs (or a previous run).
    if let Some(existing) = find_existing_note(orig, &sections, e_phoff, e_phnum, e_shstrndx)? {
        if existing.desc == desc {
            return Ok(Outcome::Unchanged);
        }
        if existing.desc.len() != desc.len() {
            bail!(
                "{} already carries a different NeoDOS note ({} bytes vs {} bytes); \
                 rebuild the binary from source before regenerating metadata",
                NOTE_SECTION,
                existing.desc.len(),
                desc.len()
            );
        }
        let mut out = orig.to_vec();
        out[existing.desc_offset..existing.desc_offset + desc.len()].copy_from_slice(desc);
        return Ok(Outcome::Replaced(out));
    }

    let note = note_blob(desc);

    // Program header slot: directly after the existing table, inside the
    // header gap before the first file content.
    let slot = e_phoff
        .checked_add(e_phnum * PHDR_SIZE)
        .ok_or_else(|| anyhow!("program header table offset overflow"))?;
    need(orig, slot, PHDR_SIZE, "free program header slot")?;
    let slot_end = slot + PHDR_SIZE;
    let mut first_data = orig.len();
    for (i, section) in sections.iter().enumerate() {
        if i == 0 || section.sh_type == SHT_NOBITS || section.size == 0 {
            continue;
        }
        if section.offset > 0 {
            first_data = first_data.min(section.offset);
        }
    }
    for i in 0..e_phnum {
        let off = e_phoff + i * PHDR_SIZE;
        let p_offset = rd_u64(orig, off + 8) as usize;
        let p_filesz = rd_u64(orig, off + 32) as usize;
        if p_filesz > 0 && p_offset > 0 {
            first_data = first_data.min(p_offset);
        }
    }
    if slot_end > first_data {
        bail!(
            "not enough room for an extra program header (slot {slot:#x}..{slot_end:#x} overlaps file content at {first_data:#x})"
        );
    }
    if orig[slot..slot_end].iter().any(|b| *b != 0) {
        bail!("program header table has no free zero-filled slot for the metadata note");
    }

    // Note + fresh section-name table + fresh section header table at EOF.
    let note_off = align_up(orig.len(), 8);
    let shstr_off = align_up(note_off + note.len(), 8);
    let mut shstr_bytes = orig[shstr.offset..shstr.offset + shstr.size].to_vec();
    let section_name_off = shstr_bytes.len();
    shstr_bytes.extend_from_slice(NOTE_SECTION.as_bytes());
    shstr_bytes.push(0);
    let shdr_off = align_up(shstr_off + shstr_bytes.len(), 8);
    let total = shdr_off + (e_shnum + 1) * SHDR_SIZE;

    let mut out = vec![0u8; total];
    out[..orig.len()].copy_from_slice(orig);
    out[note_off..note_off + note.len()].copy_from_slice(&note);
    out[shstr_off..shstr_off + shstr_bytes.len()].copy_from_slice(&shstr_bytes);

    // Existing section headers, with the name table relocated to its copy.
    for i in 0..e_shnum {
        let src = e_shoff + i * SHDR_SIZE;
        let dst = shdr_off + i * SHDR_SIZE;
        out[dst..dst + SHDR_SIZE].copy_from_slice(&orig[src..src + SHDR_SIZE]);
        if i == e_shstrndx {
            wr_u64(&mut out[dst..], 24, shstr_off as u64);
            wr_u64(&mut out[dst..], 32, shstr_bytes.len() as u64);
        }
    }

    let new_shdr = shdr_off + e_shnum * SHDR_SIZE;
    wr_u32(&mut out[new_shdr..], 0, section_name_off as u32); // sh_name
    wr_u32(&mut out[new_shdr..], 4, SHT_NOTE); // sh_type
    wr_u64(&mut out[new_shdr..], 8, 0); // sh_flags (not allocated, not loaded)
    wr_u64(&mut out[new_shdr..], 16, 0); // sh_addr
    wr_u64(&mut out[new_shdr..], 24, note_off as u64); // sh_offset
    wr_u64(&mut out[new_shdr..], 32, note.len() as u64); // sh_size
    wr_u32(&mut out[new_shdr..], 40, 0); // sh_link
    wr_u32(&mut out[new_shdr..], 44, 0); // sh_info
    wr_u64(&mut out[new_shdr..], 48, 4); // sh_addralign
    wr_u64(&mut out[new_shdr..], 56, 0); // sh_entsize

    // PT_NOTE program header in the free slot.
    wr_u32(&mut out[slot..], 0, PT_NOTE);
    wr_u32(&mut out[slot..], 4, PF_R);
    wr_u64(&mut out[slot..], 8, note_off as u64);
    wr_u64(&mut out[slot..], 16, 0);
    wr_u64(&mut out[slot..], 24, 0);
    wr_u64(&mut out[slot..], 32, note.len() as u64);
    wr_u64(&mut out[slot..], 40, note.len() as u64);
    wr_u64(&mut out[slot..], 48, 4);

    // Header updates: phnum +1, section table moved, count +1.
    wr_u16(&mut out, 56, (e_phnum + 1) as u16);
    wr_u64(&mut out, 40, shdr_off as u64);
    wr_u16(&mut out, 60, (e_shnum + 1) as u16);

    Ok(Outcome::Added(out))
}

struct ExistingNote<'a> {
    desc: &'a [u8],
    desc_offset: usize,
}

fn find_existing_note<'a>(
    data: &'a [u8],
    sections: &[Section],
    e_phoff: usize,
    e_phnum: usize,
    e_shstrndx: usize,
) -> Result<Option<ExistingNote<'a>>> {
    let shstr = &sections[e_shstrndx];
    for section in sections.iter().skip(1) {
        if section.sh_type != SHT_NOTE || section.size == 0 {
            continue;
        }
        if section_name(data, sections, shstr, section)? != NOTE_SECTION {
            continue;
        }
        need(data, section.offset, section.size, NOTE_SECTION)?;
        if let Some(note) = parse_note(&data[section.offset..section.offset + section.size]) {
            return Ok(Some(ExistingNote {
                desc: note.0,
                desc_offset: section.offset + note.1,
            }));
        }
    }
    for i in 0..e_phnum {
        let off = e_phoff + i * PHDR_SIZE;
        if rd_u32(data, off) != PT_NOTE {
            continue;
        }
        let p_offset = rd_u64(data, off + 8) as usize;
        let p_filesz = rd_u64(data, off + 32) as usize;
        if p_filesz == 0 {
            continue;
        }
        need(data, p_offset, p_filesz, "PT_NOTE segment")?;
        if let Some(note) = parse_note(&data[p_offset..p_offset + p_filesz]) {
            return Ok(Some(ExistingNote {
                desc: note.0,
                desc_offset: p_offset + note.1,
            }));
        }
    }
    Ok(None)
}

/// Parse a NeoDOS note, returning `(descriptor, descriptor offset)`.
fn parse_note(buf: &[u8]) -> Option<(&[u8], usize)> {
    if buf.len() < 20 {
        return None;
    }
    let namesz = rd_u32(buf, 0) as usize;
    let descsz = rd_u32(buf, 4) as usize;
    let note_type = rd_u32(buf, 8);
    if note_type != NOTE_TYPE || namesz > buf.len().saturating_sub(12) {
        return None;
    }
    let name = &buf[12..12 + namesz];
    // Accept `"NeoDOS\0"` (canonical) and the older `"NeoDOS\0\0"` form.
    if !(name.starts_with(NOTE_NAME) && name[NOTE_NAME.len()..].iter().all(|b| *b == 0)) {
        return None;
    }
    let desc_start = 12 + align_up(namesz, 4);
    if desc_start.checked_add(descsz)? > buf.len() {
        return None;
    }
    Some((&buf[desc_start..desc_start + descsz], desc_start))
}

#[derive(Debug, Clone, Copy)]
struct Section {
    sh_type: u32,
    offset: usize,
    size: usize,
    name_off: u32,
}

fn read_section(data: &[u8], shoff: usize, index: usize) -> Result<Section> {
    let off = shoff + index * SHDR_SIZE;
    need(data, off, SHDR_SIZE, "section header")?;
    Ok(Section {
        name_off: rd_u32(data, off),
        sh_type: rd_u32(data, off + 4),
        offset: rd_u64(data, off + 24) as usize,
        size: rd_u64(data, off + 32) as usize,
    })
}

fn section_name(
    data: &[u8],
    _sections: &[Section],
    shstr: &Section,
    section: &Section,
) -> Result<String> {
    let start = shstr.offset + section.name_off as usize;
    let end = shstr.offset + shstr.size;
    if start >= end || end > data.len() {
        bail!("invalid section name offset {:#x}", section.name_off);
    }
    let bytes = &data[start..end];
    let len = bytes.iter().position(|b| *b == 0).unwrap_or(bytes.len());
    Ok(String::from_utf8_lossy(&bytes[..len]).to_string())
}

fn need(data: &[u8], off: usize, len: usize, what: &str) -> Result<()> {
    if off.checked_add(len).is_none_or(|end| end > data.len()) {
        bail!(
            "truncated ELF: {what} at {off:#x} (+{len:#x}) exceeds {} bytes",
            data.len()
        );
    }
    Ok(())
}

fn align_up(value: usize, align: usize) -> usize {
    (value + align - 1) & !(align - 1)
}

fn rd_u16(data: &[u8], off: usize) -> u16 {
    u16::from_le_bytes([data[off], data[off + 1]])
}

fn rd_u32(data: &[u8], off: usize) -> u32 {
    u32::from_le_bytes([data[off], data[off + 1], data[off + 2], data[off + 3]])
}

fn rd_u64(data: &[u8], off: usize) -> u64 {
    u64::from_le_bytes([
        data[off],
        data[off + 1],
        data[off + 2],
        data[off + 3],
        data[off + 4],
        data[off + 5],
        data[off + 6],
        data[off + 7],
    ])
}

fn wr_u16(data: &mut [u8], off: usize, value: u16) {
    data[off..off + 2].copy_from_slice(&value.to_le_bytes());
}

fn wr_u32(data: &mut [u8], off: usize, value: u32) {
    data[off..off + 4].copy_from_slice(&value.to_le_bytes());
}

fn wr_u64(data: &mut [u8], off: usize, value: u64) {
    data[off..off + 8].copy_from_slice(&value.to_le_bytes());
}

/// Convenience: parse a crate manifest and inject its note into `nxe`.
pub fn inject_manifest(nxe: &Path, manifest: &Path, arch: &str) -> Result<Option<Injection>> {
    let parsed = parse_manifest(manifest, arch)?;
    if !parsed.enabled {
        return Ok(None);
    }
    inject_note(nxe, &parsed.metadata.encode_desc()).map(Some)
}

#[cfg(test)]
mod tests {
    use super::*;

    const MANIFEST: &str = r#"
[package]
name = "hello"
version = "1.2.3"
edition = "2021"
description = "Hello world command"
authors = ["NeoDOS Team <team@neodos.dev>", "Second Author"]
license = "MIT"

[dependencies]
libneodos = { path = "../../libneodos" }
libargs = { path = "../../libntargs" }
"#;

    fn fixture_elf() -> Vec<u8> {
        fixture_elf_with_text_offset(0x1000)
    }

    /// Minimal ELF64: header, one PT_LOAD, `.text`, `.shstrtab` and a 3-entry
    /// section header table.
    fn fixture_elf_with_text_offset(text_offset: usize) -> Vec<u8> {
        let shstr_off = text_offset + 0x100;
        let shstr = b"\0.text\0.shstrtab\0";
        let shoff = align_up(shstr_off + shstr.len(), 8);
        let total = shoff + 3 * SHDR_SIZE;
        let mut elf = vec![0u8; total];

        elf[0..4].copy_from_slice(b"\x7fELF");
        elf[4] = 2; // ELFCLASS64
        elf[5] = 1; // ELFDATA2LSB
        elf[6] = 1; // EV_CURRENT
        wr_u16(&mut elf, 16, 3); // ET_DYN
        wr_u16(&mut elf, 18, 62); // EM_X86_64
        wr_u32(&mut elf, 20, 1);
        wr_u64(&mut elf, 24, 0); // e_entry
        wr_u64(&mut elf, 32, EHDR_SIZE as u64); // e_phoff
        wr_u64(&mut elf, 40, shoff as u64); // e_shoff
        wr_u16(&mut elf, 52, EHDR_SIZE as u16); // e_ehsize
        wr_u16(&mut elf, 54, PHDR_SIZE as u16);
        wr_u16(&mut elf, 56, 1); // e_phnum
        wr_u16(&mut elf, 58, SHDR_SIZE as u16);
        wr_u16(&mut elf, 60, 3); // e_shnum
        wr_u16(&mut elf, 62, 2); // e_shstrndx

        let ph = EHDR_SIZE;
        wr_u32(&mut elf, ph, 1); // PT_LOAD
        wr_u32(&mut elf, ph + 4, 5); // R+X
        wr_u64(&mut elf, ph + 8, text_offset as u64);
        wr_u64(&mut elf, ph + 32, 0x100);
        wr_u64(&mut elf, ph + 40, 0x100);
        wr_u64(&mut elf, ph + 48, 0x1000);

        for (i, b) in elf[text_offset..text_offset + 0x100].iter_mut().enumerate() {
            *b = (i % 251) as u8;
        }
        elf[shstr_off..shstr_off + shstr.len()].copy_from_slice(shstr);

        // Section 1: .text
        let s1 = shoff + SHDR_SIZE;
        wr_u32(&mut elf, s1, 1); // sh_name -> ".text"
        wr_u32(&mut elf, s1 + 4, 1); // SHT_PROGBITS
        wr_u64(&mut elf, s1 + 8, 0x6); // ALLOC|EXEC
        wr_u64(&mut elf, s1 + 24, text_offset as u64);
        wr_u64(&mut elf, s1 + 32, 0x100);
        wr_u64(&mut elf, s1 + 48, 16);

        // Section 2: .shstrtab
        let s2 = shoff + 2 * SHDR_SIZE;
        wr_u32(&mut elf, s2, 7); // sh_name -> ".shstrtab"
        wr_u32(&mut elf, s2 + 4, 3); // SHT_STRTAB
        wr_u64(&mut elf, s2 + 24, shstr_off as u64);
        wr_u64(&mut elf, s2 + 32, shstr.len() as u64);
        wr_u64(&mut elf, s2 + 48, 1);
        elf
    }

    fn parse_desc(desc: &[u8]) -> Vec<(u16, Vec<u8>)> {
        let mut out = Vec::new();
        let mut pos = 0;
        while pos + 4 <= desc.len() {
            let tag = rd_u16(desc, pos);
            let len = rd_u16(desc, pos + 2) as usize;
            pos += 4;
            out.push((tag, desc[pos..pos + len].to_vec()));
            pos += len;
        }
        assert_eq!(pos, desc.len(), "TLV stream has trailing bytes");
        out
    }

    fn field(fields: &[(u16, Vec<u8>)], tag: u16) -> Option<&[u8]> {
        fields
            .iter()
            .find(|(t, _)| *t == tag)
            .map(|(_, v)| v.as_slice())
    }

    #[test]
    fn parses_package_fields() {
        let m = parse_manifest_str(MANIFEST, "Cargo.toml", "x86_64").unwrap();
        assert!(m.enabled);
        assert_eq!(m.metadata.product_name, "hello");
        assert_eq!(m.metadata.product_version, "1.2.3");
        assert_eq!(m.metadata.file_version, "1.2.3");
        assert_eq!(
            m.metadata.description.as_deref(),
            Some("Hello world command")
        );
        assert_eq!(
            m.metadata.author.as_deref(),
            Some("NeoDOS Team <team@neodos.dev>; Second Author")
        );
        assert_eq!(m.metadata.license.as_deref(), Some("MIT"));
        assert_eq!(m.metadata.arch.as_deref(), Some("x86_64"));
        assert_eq!(m.metadata.subsystem, SUBSYSTEM_CONSOLE);
        assert_eq!(
            m.metadata.dependencies.as_deref(),
            Some("libargs;libneodos")
        );
        assert_eq!(m.metadata.original_filename.as_deref(), Some("hello.NXE"));
        assert_eq!(m.metadata.manifest_flags, None);
    }

    #[test]
    fn parses_custom_metadata() {
        let text = r#"
[package]
name = "tool"
version = "0.4.0"

[package.metadata.nxe]
product_name = "Neo Tool"
product-version = "0.4.0-rc.1"
file-version = "0.4.0"
description = "Custom"
author = "Someone"
license = "Apache-2.0"
arch = "aarch64"
subsystem = "gui"
language = "es-ES"
min-kernel = "0.56.0"
dependencies = ["fs.nxl", "gui.nxl"]
resource-dir = "resources"
manifest-flags = ["core", "singleton"]
original-filename = "TOOL.EXE"

[dependencies]
libneodos = { path = "../../libneodos" }
"#;
        let m = parse_manifest_str(text, "Cargo.toml", "x86_64").unwrap();
        let md = &m.metadata;
        assert_eq!(md.product_name, "Neo Tool");
        assert_eq!(md.product_version, "0.4.0-rc.1");
        assert_eq!(md.file_version, "0.4.0");
        assert_eq!(md.subsystem, SUBSYSTEM_GUI);
        assert_eq!(md.dependencies.as_deref(), Some("fs.nxl;gui.nxl"));
        assert_eq!(md.manifest_flags, Some(FLAG_CORE | FLAG_SINGLETON));
        assert_eq!(md.resource_dir.as_deref(), Some("resources"));
        assert_eq!(md.original_filename.as_deref(), Some("TOOL.EXE"));
    }

    #[test]
    fn disabled_metadata_is_reported() {
        let text = "[package]\nname = \"x\"\nversion = \"1.0.0\"\n[package.metadata.nxe]\nenabled = false\n";
        let m = parse_manifest_str(text, "Cargo.toml", "x86_64").unwrap();
        assert!(!m.enabled);
    }

    #[test]
    fn tlv_entries_use_little_endian_tag_and_length() {
        let m = parse_manifest_str(MANIFEST, "Cargo.toml", "x86_64").unwrap();
        let desc = m.metadata.encode_desc();
        let fields = parse_desc(&desc);
        assert_eq!(&desc[0..2], &TAG_PRODUCT_NAME.to_le_bytes());
        assert_eq!(&desc[2..4], &(5u16).to_le_bytes());
        assert_eq!(field(&fields, TAG_PRODUCT_NAME), Some(b"hello".as_slice()));

        let mut tags: Vec<u16> = fields.iter().map(|(t, _)| *t).collect();
        let sorted = {
            let mut s = tags.clone();
            s.sort_unstable();
            s
        };
        assert_eq!(tags, sorted, "tags must be emitted in ascending order");
        tags.dedup();
        assert_eq!(tags.len(), sorted.len(), "duplicate tags are not allowed");

        let subsystem = field(&fields, TAG_SUBSYSTEM).unwrap();
        assert_eq!(subsystem, &SUBSYSTEM_CONSOLE.to_le_bytes());
    }

    #[test]
    fn icon_tag_is_encoded_last() {
        let mut m = parse_manifest_str(MANIFEST, "Cargo.toml", "x86_64").unwrap();
        m.metadata.icon = Some(vec![0xAA, 0xBB, 0xCC]);
        let fields = parse_desc(&m.metadata.encode_desc());
        assert_eq!(field(&fields, TAG_ICON), Some(&[0xAA, 0xBB, 0xCC][..]));
        let last = fields.last().unwrap().0;
        assert_eq!(last, TAG_ICON);
    }

    #[test]
    fn icon_requires_manifest_directory() {
        let text = "[package]\nname = \"x\"\nversion = \"1.0.0\"\n[package.metadata.nxe]\nicon = \"missing.ico\"\n";
        let err = parse_manifest_str(text, "Cargo.toml", "x86_64").unwrap_err().to_string();
        assert!(err.contains("requires a manifest directory"));
    }

    #[test]
    fn note_header_matches_specification() {
        let m = parse_manifest_str(MANIFEST, "Cargo.toml", "x86_64").unwrap();
        let desc = m.metadata.encode_desc();
        let blob = note_blob(&desc);
        assert_eq!(&blob[0..4], &(NOTE_NAME.len() as u32).to_le_bytes());
        assert_eq!(&blob[4..8], &(desc.len() as u32).to_le_bytes());
        assert_eq!(&blob[8..12], &1u32.to_le_bytes());
        assert_eq!(&blob[12..20], b"NeoDOS\0\0");
        assert_eq!(&blob[20..20 + desc.len()], &desc[..]);
        assert_eq!(blob.len() % 4, 0);
    }

    #[test]
    fn version_propagates_to_product_and_file_version() {
        let mut meta = parse_manifest_str(MANIFEST, "Cargo.toml", "x86_64")
            .unwrap()
            .metadata;
        let first = meta.encode_desc();
        meta.product_version = "1.2.4".into();
        meta.file_version = "1.2.4".into();
        let second = meta.encode_desc();
        assert_ne!(first, second);
        let fields = parse_desc(&second);
        assert_eq!(field(&fields, TAG_PRODUCT_VER), Some(b"1.2.4".as_slice()));
        assert_eq!(field(&fields, TAG_FILE_VERSION), Some(b"1.2.4".as_slice()));
    }

    #[test]
    fn missing_required_fields_fail_clearly() {
        let no_package = "[workspace]\nmembers = []\n";
        let err = parse_manifest_str(no_package, "Cargo.toml", "x86_64")
            .unwrap_err()
            .to_string();
        assert!(err.contains("missing [package] table"), "{err}");

        let no_name = "[package]\nversion = \"1.0.0\"\n";
        let err = parse_manifest_str(no_name, "Cargo.toml", "x86_64")
            .unwrap_err()
            .to_string();
        assert!(err.contains("package.name is required"), "{err}");

        let no_version = "[package]\nname = \"x\"\n";
        let err = parse_manifest_str(no_version, "Cargo.toml", "x86_64")
            .unwrap_err()
            .to_string();
        assert!(err.contains("package.version is required"), "{err}");

        let bad_version = "[package]\nname = \"x\"\nversion = \"1.2\"\n";
        let err = parse_manifest_str(bad_version, "Cargo.toml", "x86_64")
            .unwrap_err()
            .to_string();
        assert!(err.contains("not a valid version"), "{err}");
    }

    #[test]
    fn invalid_custom_fields_fail_clearly() {
        let unknown =
            "[package]\nname = \"x\"\nversion = \"1.0.0\"\n[package.metadata.nxe]\nfoo = 1\n";
        let err = parse_manifest_str(unknown, "Cargo.toml", "x86_64")
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("unknown [package.metadata.nxe] key \"foo\""),
            "{err}"
        );

        let bad_sub = "[package]\nname = \"x\"\nversion = \"1.0.0\"\n[package.metadata.nxe]\nsubsystem = \"kernel\"\n";
        let err = parse_manifest_str(bad_sub, "Cargo.toml", "x86_64")
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("invalid (use native, console or gui)"),
            "{err}"
        );

        let bad_flag = "[package]\nname = \"x\"\nversion = \"1.0.0\"\n[package.metadata.nxe]\nmanifest-flags = [\"fast\"]\n";
        let err = parse_manifest_str(bad_flag, "Cargo.toml", "x86_64")
            .unwrap_err()
            .to_string();
        assert!(err.contains("use core, boot, noaslr, singleton"), "{err}");

        let wrong_type = "[package]\nname = \"x\"\nversion = \"1.0.0\"\n[package.metadata.nxe]\ndescription = 42\n";
        let err = parse_manifest_str(wrong_type, "Cargo.toml", "x86_64")
            .unwrap_err()
            .to_string();
        assert!(err.contains("must be a non-empty string"), "{err}");
    }

    #[test]
    fn injection_adds_note_and_section() {
        let elf = fixture_elf();
        let m = parse_manifest_str(MANIFEST, "Cargo.toml", "x86_64").unwrap();
        let desc = m.metadata.encode_desc();
        let Outcome::Added(out) = inject_note_bytes(&elf, &desc).unwrap() else {
            panic!("expected a new note");
        };

        assert_eq!(rd_u16(&out, 56), 2, "e_phnum must grow by one");
        let phnum = rd_u16(&out, 56) as usize;
        let note_ph = EHDR_SIZE + (phnum - 1) * PHDR_SIZE;
        assert_eq!(rd_u32(&out, note_ph), PT_NOTE);
        assert_eq!(rd_u32(&out, note_ph + 4), PF_R);
        let note_off = rd_u64(&out, note_ph + 8) as usize;
        let note_len = rd_u64(&out, note_ph + 32) as usize;
        assert_eq!(note_len, rd_u64(&out, note_ph + 40) as usize);

        let note = &out[note_off..note_off + note_len];
        assert_eq!(rd_u32(note, 0), NOTE_NAME.len() as u32);
        assert_eq!(rd_u32(note, 4) as usize, desc.len());
        assert_eq!(rd_u32(note, 8), 1);
        assert_eq!(&note[12..20], b"NeoDOS\0\0");
        assert_eq!(&note[20..20 + desc.len()], &desc[..]);

        // New section header: SHT_NOTE, named .note.neodos.
        let shnum = rd_u16(&out, 60) as usize;
        let shstrndx = rd_u16(&out, 62) as usize;
        assert_eq!(shnum, 4);
        let shoff = rd_u64(&out, 40) as usize;
        let sections = (0..shnum)
            .map(|i| read_section(&out, shoff, i))
            .collect::<Result<Vec<_>>>()
            .unwrap();
        let shstr = sections[shstrndx];
        let note_section = sections[3];
        assert_eq!(note_section.sh_type, SHT_NOTE);
        assert_eq!(
            section_name(&out, &sections, &shstr, &note_section).unwrap(),
            NOTE_SECTION
        );
        assert_eq!(note_section.offset, note_off);
        assert_eq!(note_section.size, note_len);

        // Loadable content is untouched.
        assert_eq!(&out[0x1000..0x1100], &elf[0x1000..0x1100]);
        assert_eq!(rd_u64(&out, 32), EHDR_SIZE as u64);
    }

    #[test]
    fn injection_is_idempotent() {
        let elf = fixture_elf();
        let desc = parse_manifest_str(MANIFEST, "Cargo.toml", "x86_64")
            .unwrap()
            .metadata
            .encode_desc();
        let Outcome::Added(first) = inject_note_bytes(&elf, &desc).unwrap() else {
            panic!("expected a new note");
        };
        let Outcome::Unchanged = inject_note_bytes(&first, &desc).unwrap() else {
            panic!("second injection must be a no-op");
        };

        // Same-size replacement rewrites the descriptor in place.
        let mut changed = desc.clone();
        let last = changed.len() - 1;
        changed[last] ^= 0x20;
        let Outcome::Replaced(second) = inject_note_bytes(&first, &changed).unwrap() else {
            panic!("expected in-place replacement");
        };
        assert_eq!(second.len(), first.len());
        let phnum = rd_u16(&second, 56) as usize;
        let note_off = rd_u64(&second, EHDR_SIZE + (phnum - 1) * PHDR_SIZE + 8) as usize;
        assert_eq!(
            &second[note_off + 20..note_off + 20 + changed.len()],
            &changed[..]
        );
    }

    #[test]
    fn differing_note_size_is_rejected() {
        let elf = fixture_elf();
        let mut meta = parse_manifest_str(MANIFEST, "Cargo.toml", "x86_64")
            .unwrap()
            .metadata;
        let Outcome::Added(injected) = inject_note_bytes(&elf, &meta.encode_desc()).unwrap() else {
            panic!("expected a new note");
        };
        meta.description = Some("a much longer description than before".into());
        let err = inject_note_bytes(&injected, &meta.encode_desc())
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("already carries a different NeoDOS note"),
            "{err}"
        );
    }

    #[test]
    fn rejects_non_elf_input() {
        let err = inject_note_bytes(b"not an elf", &[])
            .unwrap_err()
            .to_string();
        assert!(err.contains("too small"), "{err}");
        let err = inject_note_bytes(&[0u8; 64], &[]).unwrap_err().to_string();
        assert!(err.contains("bad magic"), "{err}");
    }

    #[test]
    fn rejects_missing_program_header_space() {
        // .text starts right after the header, leaving no free phdr slot.
        let elf = fixture_elf_with_text_offset(EHDR_SIZE + PHDR_SIZE);
        let desc = parse_manifest_str(MANIFEST, "Cargo.toml", "x86_64")
            .unwrap()
            .metadata
            .encode_desc();
        let err = inject_note_bytes(&elf, &desc).unwrap_err().to_string();
        assert!(
            err.contains("not enough room for an extra program header"),
            "{err}"
        );
    }

    #[test]
    fn missing_description_omits_tag() {
        let text = "[package]\nname = \"bare\"\nversion = \"2.0.0\"\n";
        let m = parse_manifest_str(text, "Cargo.toml", "x86_64").unwrap();
        let fields = parse_desc(&m.metadata.encode_desc());
        assert!(field(&fields, TAG_DESCRIPTION).is_none());
        assert!(field(&fields, TAG_DEPENDENCIES).is_none());
    }
}
