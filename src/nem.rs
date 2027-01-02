//! NEM driver configuration, compilation and packaging inside NeoDev.
//!
//! NEM driver projects live under `drivers/<name>/` with a `Cargo.toml`
//! containing a `[package.metadata.nem]` table. NeoDev compiles the Rust
//! source directly with `rustc` (inheriting stdout/stderr so warnings are
//! never swallowed), packs the resulting ELF `.o` into NEM v3 in-process via
//! [`crate::nem_pack`], and writes `<name>.nem` into the per-run output
//! directory (`BOOT/` or `SYSTEM/` or `DEMAND/` depending on category).

use crate::discovery::{Discovery, Project};
use crate::nem_pack::{self, NemPackOptions, NemPackStats};
use crate::report;
use anyhow::{anyhow, bail, Context, Result};
use colored::*;
use std::ffi::OsString;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Instant;

pub const CATEGORY_BOOT: u16 = 0;
pub const CATEGORY_SYSTEM: u16 = 1;
pub const CATEGORY_DEMAND: u16 = 2;

const DEFAULT_TARGET: &str = "x86_64-unknown-none";
const DEFAULT_DRIVER_TYPE: u16 = 2;
const DEFAULT_ABI_MIN: u16 = 1;
const DEFAULT_ABI_TARGET: u16 = 1;
const DEFAULT_ABI_MAX: u16 = 2;

/// Build settings for one NEM driver from `[package.metadata.nem]`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NemConfig {
    pub name: String,
    pub category: u16,
    pub driver_type: u16,
    pub abi_min: u16,
    pub abi_target: u16,
    pub abi_max: u16,
    pub flags: u32,
    pub target: String,
    /// Source file resolved relative to the crate's `Cargo.toml` directory.
    pub src: PathBuf,
}

impl NemConfig {
    /// Parse `Cargo.toml`. Returns `Ok(None)` when the manifest is not a NEM
    /// driver crate (no `[package.metadata.nem]` table).
    pub fn from_manifest(manifest_path: &Path) -> Result<Option<NemConfig>> {
        let source = manifest_path.display().to_string();
        let text = std::fs::read_to_string(manifest_path)
            .with_context(|| format!("cannot read {source}"))?;
        let doc: toml::Value = toml::from_str(&text)
            .with_context(|| format!("{source}: invalid TOML"))?;

        let custom = doc
            .get("package")
            .and_then(|p| p.get("metadata"))
            .and_then(|m| m.get("nem"));
        let Some(custom) = custom else {
            return Ok(None);
        };
        let table = custom
            .as_table()
            .ok_or_else(|| anyhow!("{source}: [package.metadata.nem] must be a table"))?;

        let dir = manifest_path.parent().unwrap_or_else(|| Path::new("."));
        let dir_name = dir
            .file_name()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default();

        let default_src = doc
            .get("lib")
            .and_then(|l| l.get("path"))
            .and_then(|p| p.as_str())
            .unwrap_or("src/lib.rs");

        let mut name = if dir_name.is_empty() {
            None
        } else {
            Some(dir_name)
        };
        let mut category = CATEGORY_SYSTEM;
        let mut driver_type = DEFAULT_DRIVER_TYPE;
        let mut abi_min = DEFAULT_ABI_MIN;
        let mut abi_target = DEFAULT_ABI_TARGET;
        let mut abi_max = DEFAULT_ABI_MAX;
        let mut flags = 0u32;
        let mut target = DEFAULT_TARGET.to_string();
        let mut src = dir.join(default_src);

        for (raw_key, value) in table {
            let key = raw_key.replace('_', "-");
            match key.as_str() {
                "name" => {
                    let v = as_string(value, raw_key, &source)?;
                    validate_name(&v, &source)?;
                    name = Some(v);
                }
                "category" => category = parse_category(value, raw_key, &source)?,
                "driver-type" => {
                    let v = as_u64(value, raw_key, &source)?;
                    if v > 5 {
                        bail!("{source}: [package.metadata.nem] {raw_key} must be 0..=5");
                    }
                    driver_type = v as u16;
                }
                "abi-min" => abi_min = as_u16(value, raw_key, &source)?,
                "abi-target" => abi_target = as_u16(value, raw_key, &source)?,
                "abi-max" => abi_max = as_u16(value, raw_key, &source)?,
                "flags" => {
                    let v = as_u64(value, raw_key, &source)?;
                    flags = u32::try_from(v).map_err(|_| {
                        anyhow!("{source}: [package.metadata.nem] {raw_key} must fit in u32")
                    })?;
                }
                "target" => {
                    let v = as_string(value, raw_key, &source)?;
                    if v.trim().is_empty() {
                        bail!("{source}: [package.metadata.nem] target must not be empty");
                    }
                    target = v;
                }
                "src" => {
                    let v = as_string(value, raw_key, &source)?;
                    if v.trim().is_empty() {
                        bail!("{source}: [package.metadata.nem] src must not be empty");
                    }
                    src = dir.join(v);
                }
                other => bail!(
                    "{source}: unknown [package.metadata.nem] key \"{other}\"; allowed keys: \
                     name, category, driver-type, abi-min, abi-target, abi-max, flags, target, src"
                ),
            }
        }

        let name = name.ok_or_else(|| {
            anyhow!("{source}: [package.metadata.nem] name is required when directory name is empty")
        })?;
        validate_name(&name, &source)?;
        if !(abi_min <= abi_target && abi_target <= abi_max) {
            bail!(
                "{source}: [package.metadata.nem] requires abi-min <= abi-target <= abi-max \
                 (got {abi_min}, {abi_target}, {abi_max})"
            );
        }

        Ok(Some(NemConfig {
            name,
            category,
            driver_type,
            abi_min,
            abi_target,
            abi_max,
            flags,
            target,
            src,
        }))
    }

    fn pack_options(&self) -> NemPackOptions {
        NemPackOptions {
            name: self.name.clone(),
            flags: self.flags,
            abi_min: self.abi_min,
            abi_target: self.abi_target,
            abi_max: self.abi_max,
            driver_type: self.driver_type,
            category: self.category,
        }
    }
}

fn validate_name(name: &str, source: &str) -> Result<()> {
    if name.is_empty() || !name.is_ascii() || name.contains('\0') || name.contains('/') {
        bail!("{source}: [package.metadata.nem] name {name:?} must be non-empty ASCII without '/' or NUL");
    }
    Ok(())
}

fn as_string(value: &toml::Value, key: &str, source: &str) -> Result<String> {
    value
        .as_str()
        .map(str::to_string)
        .ok_or_else(|| anyhow!("{source}: [package.metadata.nem] {key} must be a string"))
}

fn as_u64(value: &toml::Value, key: &str, source: &str) -> Result<u64> {
    let n = value
        .as_integer()
        .ok_or_else(|| anyhow!("{source}: [package.metadata.nem] {key} must be an integer"))?;
    u64::try_from(n)
        .map_err(|_| anyhow!("{source}: [package.metadata.nem] {key} must be non-negative"))
}

fn as_u16(value: &toml::Value, key: &str, source: &str) -> Result<u16> {
    let n = as_u64(value, key, source)?;
    u16::try_from(n)
        .map_err(|_| anyhow!("{source}: [package.metadata.nem] {key} must fit in u16 (0..=65535)"))
}

fn parse_category(value: &toml::Value, key: &str, source: &str) -> Result<u16> {
    if let Some(s) = value.as_str() {
        return match s.trim().to_ascii_lowercase().as_str() {
            "boot" => Ok(CATEGORY_BOOT),
            "system" => Ok(CATEGORY_SYSTEM),
            "demand" => Ok(CATEGORY_DEMAND),
            _ => bail!(
                "{source}: [package.metadata.nem] {key} \"{s}\" is invalid (use boot, system, demand or 0..2)"
            ),
        };
    }
    let n = as_u64(value, key, source)?;
    match n {
        0..=2 => Ok(n as u16),
        _ => bail!("{source}: [package.metadata.nem] {key} must be boot, system, demand or 0..=2"),
    }
}

/// Output subdirectory (`BOOT`, `SYSTEM` or `DEMAND`) for a NEM category.
pub fn category_dir(category: u16) -> &'static str {
    match category {
        CATEGORY_BOOT => "BOOT",
        CATEGORY_DEMAND => "DEMAND",
        _ => "SYSTEM",
    }
}

/// Per-process output root shared by NEM build and image packaging.
pub fn out_root() -> PathBuf {
    std::env::temp_dir().join(format!("nem_drivers_{}", std::process::id()))
}

fn project_manifest(project: &Project) -> PathBuf {
    project
        .cargo_toml
        .clone()
        .unwrap_or_else(|| project.path.join("Cargo.toml"))
}

fn project_config(project: &Project) -> Result<NemConfig> {
    let manifest = project_manifest(project);
    NemConfig::from_manifest(&manifest)?.ok_or_else(|| {
        anyhow!(
            "{}: missing [package.metadata.nem] table",
            manifest.display()
        )
    })
}

fn expected_nem_path(project: &Project, out_root: &Path) -> Option<PathBuf> {
    let cfg = project_config(project).ok()?;
    Some(
        out_root
            .join(category_dir(cfg.category))
            .join(format!("{}.nem", cfg.name)),
    )
}

/// Best-effort `rustup target add` in the driver's directory so rustup picks
/// up that driver's `rust-toolchain.toml` (e.g. nightly for `ps2mouse`).
fn ensure_rustc_target(target: &str, project_dir: &Path) {
    let _ = Command::new("rustup")
        .args(["target", "add", target])
        .current_dir(project_dir)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

/// Compile one NEM driver with `rustc` and pack it into `<out_root>/<CAT>/<name>.nem`.
/// stdout/stderr from `rustc` are inherited so warnings and errors are shown live.
pub fn compile_and_pack(
    cfg: &NemConfig,
    project_dir: &Path,
    out_root: &Path,
) -> Result<(PathBuf, NemPackStats)> {
    let output_dir = out_root.join(category_dir(cfg.category));
    std::fs::create_dir_all(&output_dir)
        .with_context(|| format!("cannot create {}", output_dir.display()))?;

    let obj_file = output_dir.join(format!("{}.o", cfg.name));
    let nem_file = output_dir.join(format!("{}.nem", cfg.name));
    // Remove stale outputs first so a failed build can never leave an older
    // .nem behind that image packaging might mistake for fresh output.
    let _ = std::fs::remove_file(&obj_file);
    let _ = std::fs::remove_file(&nem_file);

    if !cfg.src.is_file() {
        bail!("{}: NEM source file not found: {}", cfg.name, cfg.src.display());
    }

    let rustc = std::env::var_os("RUSTC").unwrap_or_else(|| OsString::from("rustc"));
    let status = Command::new(&rustc)
        .arg("--target")
        .arg(&cfg.target)
        .arg("--crate-type")
        .arg("lib")
        .arg("--emit")
        .arg("obj")
        .arg("-C")
        .arg("panic=abort")
        .arg("-C")
        .arg("debuginfo=0")
        .arg("-C")
        .arg("opt-level=z")
        .arg("-C")
        .arg("codegen-units=1")
        .arg("-C")
        .arg("relocation-model=static")
        .arg("--edition")
        .arg("2021")
        .arg("-o")
        .arg(&obj_file)
        .arg(&cfg.src)
        .current_dir(project_dir)
        .stdin(Stdio::null())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit())
        .status()
        .with_context(|| {
            format!(
                "failed to run rustc for NEM driver {} (check RUSTC / PATH)",
                cfg.name
            )
        })?;

    if !status.success() {
        let _ = std::fs::remove_file(&obj_file);
        bail!("rustc failed for NEM driver {} ({status})", cfg.name);
    }

    let obj_data = std::fs::read(&obj_file)
        .with_context(|| format!("cannot read object file {}", obj_file.display()))?;
    let packed = nem_pack::pack_nem_v3(&obj_data, &cfg.pack_options());
    let _ = std::fs::remove_file(&obj_file);
    let (bytes, stats) = packed?;

    std::fs::write(&nem_file, &bytes)
        .with_context(|| format!("cannot write {}", nem_file.display()))?;
    Ok((nem_file, stats))
}

/// Build every discovered NEM driver into `out_root`.
pub fn build_drivers(disc: &Discovery, out_root: &Path) -> Result<Vec<(String, bool)>> {
    let start = Instant::now();
    println!("{} Building NEM drivers...", "[*]".bold().cyan());

    let mut configs: Vec<Option<NemConfig>> = Vec::with_capacity(disc.nem_drivers.len());
    for project in &disc.nem_drivers {
        match project_config(project) {
            Ok(cfg) => configs.push(Some(cfg)),
            Err(err) => {
                eprintln!("  {} {}: {:#}", "[!]".bold().red(), project.name, err);
                configs.push(None);
            }
        }
    }

    let mut results = Vec::with_capacity(disc.nem_drivers.len());
    for (project, cfg_opt) in disc.nem_drivers.iter().zip(configs) {
        print!("  {:20} ", project.name);
        io::stdout().flush()?;

        let res = match cfg_opt {
            Some(cfg) => {
                ensure_rustc_target(&cfg.target, &project.path);
                compile_and_pack(&cfg, &project.path, out_root)
            }
            None => Err(anyhow!("invalid [package.metadata.nem] configuration")),
        };
        match res {
            Ok((path, _stats)) => {
                let size = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
                println!(
                    "{} [OK] ({})",
                    "[✓]".bold().green(),
                    report::fmt_size(size)
                );
                results.push((project.name.clone(), true));
            }
            Err(err) => {
                println!("{}", "[FAIL]".bold().red());
                eprintln!("      {:#}", err);
                results.push((project.name.clone(), false));
            }
        }
    }
    let elapsed = start.elapsed().as_secs_f64();
    if results.iter().all(|(_, ok)| *ok) {
        println!("{} NEM drivers built in {:.1}s", "[✓]".bold().green(), elapsed);
    } else {
        println!("{} NEM driver build finished with failures in {:.1}s", "[!]".bold().red(), elapsed);
    }
    Ok(results)
}

/// Return `true` when every discovered NEM driver already has a `.nem` file in
/// this process's output directory.
pub fn all_outputs_exist(disc: &Discovery, out_root: &Path) -> bool {
    disc.nem_drivers
        .iter()
        .all(|p| expected_nem_path(p, out_root).map(|f| f.is_file()).unwrap_or(false))
}

/// Resolve `.nem` image entries (`(vfs_path, host_path)`) for all discovered
/// drivers, preferring fresh per-run output over `data/nem_bin` copies.
pub fn image_driver_sources(
    neodos_root: &Path,
    disc: &Discovery,
    out_root: &Path,
) -> Result<Vec<(String, PathBuf)>> {
    let mut found: Vec<(String, PathBuf)> = Vec::new();
    for project in &disc.nem_drivers {
        let cfg = project_config(project)?;
        let sub = category_dir(cfg.category);
        let fname = format!("{}.nem", cfg.name);
        let fresh = out_root.join(sub).join(&fname);
        let fallback = neodos_root
            .join("data")
            .join("nem_bin")
            .join(sub)
            .join(&fname);
        let chosen = if fresh.is_file() {
            Some(fresh)
        } else if fallback.is_file() {
            Some(fallback)
        } else {
            None
        };
        if let Some(path) = chosen {
            found.push((format!("/NeoDOS/System/drivers/{fname}"), path));
        }
    }
    found.sort_by(|a, b| a.0.cmp(&b.0));
    found.dedup_by(|a, b| a.0 == b.0);
    Ok(found)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn temp_dir(tag: &str) -> PathBuf {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let p = std::env::temp_dir().join(format!(
            "neodev-nem-test-{}-{}-{}",
            std::process::id(),
            tag,
            n
        ));
        let _ = std::fs::remove_dir_all(&p);
        std::fs::create_dir_all(&p).unwrap();
        p
    }

    fn write_manifest(dir: &Path, extra: &str) -> PathBuf {
        let toml = format!(
            "[package]\nname = \"nem-test\"\nversion = \"0.1.0\"\n[lib]\npath = \"src/lib.rs\"\n{extra}"
        );
        let path = dir.join("Cargo.toml");
        std::fs::write(&path, toml).unwrap();
        path
    }

    #[test]
    fn returns_none_without_nem_metadata() {
        let d = temp_dir("absent");
        let m = write_manifest(&d, "");
        assert!(NemConfig::from_manifest(&m).unwrap().is_none());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn defaults_match_lifecycle_system_driver() {
        let d = temp_dir("defaults");
        let m = write_manifest(&d, "[package.metadata.nem]\n");
        let cfg = NemConfig::from_manifest(&m).unwrap().unwrap();
        assert_eq!(cfg.name, d.file_name().unwrap().to_string_lossy());
        assert_eq!(cfg.category, CATEGORY_SYSTEM);
        assert_eq!(cfg.driver_type, 2);
        assert_eq!((cfg.abi_min, cfg.abi_target, cfg.abi_max), (1, 1, 2));
        assert_eq!(cfg.flags, 0);
        assert_eq!(cfg.target, "x86_64-unknown-none");
        assert_eq!(cfg.src, d.join("src/lib.rs"));
        assert_eq!(category_dir(cfg.category), "SYSTEM");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn parses_categories_and_snake_case_aliases() {
        let d = temp_dir("cats");
        let m = write_manifest(
            &d,
            "[package.metadata.nem]\ncategory = \"BOOT\"\ndriver_type = 2\nabi_min = 1\nabi_target = 1\nabi_max = 2\nname = \"rtc\"\n",
        );
        let cfg = NemConfig::from_manifest(&m).unwrap().unwrap();
        assert_eq!(cfg.category, CATEGORY_BOOT);
        assert_eq!(category_dir(cfg.category), "BOOT");
        assert_eq!(cfg.name, "rtc");

        let m2 = write_manifest(&d, "[package.metadata.nem]\ncategory = 2\n");
        let cfg2 = NemConfig::from_manifest(&m2).unwrap().unwrap();
        assert_eq!(cfg2.category, CATEGORY_DEMAND);
        assert_eq!(category_dir(cfg2.category), "DEMAND");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn rejects_invalid_metadata() {
        let d = temp_dir("bad");
        for extra in [
            "[package.metadata.nem]\ncategory = \"weird\"\n",
            "[package.metadata.nem]\ncategory = 3\n",
            "[package.metadata.nem]\ndriver-type = 9\n",
            "[package.metadata.nem]\nabi-min = 3\nabi-max = 2\n",
            "[package.metadata.nem]\nunknown-key = 1\n",
            "[package.metadata.nem]\nname = \"\"\n",
            "[package.metadata.nem]\nname = \"a/b\"\n",
            "[package.metadata.nem]\nflags = -1\n",
            "[package.metadata]\nnem = 3\n",
        ] {
            let m = write_manifest(&d, extra);
            assert!(
                NemConfig::from_manifest(&m).is_err(),
                "expected error for {extra}"
            );
        }
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn collect_files_packages_all_discovered_nem_categories() {
        let root = std::env::temp_dir().join(format!(
            "neodev-img-nem-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let cfg = crate::config::Config::default(&root);

        let mut nem_projects = Vec::new();
        for (dir, name, cat, body) in [
            ("tboot", "tboot99", "boot", &b"boot-nem"[..]),
            ("tsys", "tsys99", "system", &b"sys-nem"[..]),
            ("tdem", "tdem99", "demand", &b"dem-nem"[..]),
        ] {
            let pdir = root.join("drivers").join(dir);
            std::fs::create_dir_all(&pdir).unwrap();
            let manifest = pdir.join("Cargo.toml");
            std::fs::write(
                &manifest,
                format!("[package]\nname = \"{dir}\"\nversion = \"0.1.0\"\n[package.metadata.nem]\ncategory = \"{cat}\"\nname = \"{name}\"\n"),
            )
            .unwrap();
            let sub = match cat {
                "boot" => "BOOT",
                "demand" => "DEMAND",
                _ => "SYSTEM",
            };
            let fb = root.join("data/nem_bin").join(sub).join(format!("{name}.nem"));
            std::fs::create_dir_all(fb.parent().unwrap()).unwrap();
            std::fs::write(&fb, body).unwrap();
            nem_projects.push(crate::discovery::Project {
                name: dir.into(),
                kind: crate::discovery::ProjectKind::NemDriver,
                path: pdir,
                cargo_toml: Some(manifest),
            });
        }
        let disc = crate::discovery::Discovery {
            kernel: None,
            bootloader: None,
            user_bins: vec![],
            nxl_libs: vec![],
            nem_drivers: nem_projects,
            tools: vec![],
        };
        let files = crate::image::collect_files(&cfg, &disc).unwrap();
        for (name, body) in [
            ("tboot99", &b"boot-nem"[..]),
            ("tsys99", &b"sys-nem"[..]),
            ("tdem99", &b"dem-nem"[..]),
        ] {
            let want = format!("/NeoDOS/System/drivers/{name}.nem");
            let found = files.iter().find(|f| f.name == want).expect(&want);
            assert_eq!(found.content, body);
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn compile_and_pack_produces_nem_and_cleans_up_on_failure() {
        let d = temp_dir("compile");
        std::fs::create_dir_all(d.join("src")).unwrap();
        // Use the host Linux target (always installed with rustc) rather than
        // the bare-metal default so `cargo test` also passes on clean hosts/CI
        // runners without the `x86_64-unknown-none` target installed.
        let m = write_manifest(
            &d,
            "[package.metadata.nem]\nname = \"ctestdrv\"\ntarget = \"x86_64-unknown-linux-gnu\"\n",
        );
        let cfg = NemConfig::from_manifest(&m).unwrap().unwrap();
        let out = d.join("out");

        std::fs::write(
            d.join("src/lib.rs"),
            "#![no_std]\n#[no_mangle]\npub extern \"C\" fn driver_init() -> i32 { 0 }\n",
        )
        .unwrap();
        let (nem_path, stats) = compile_and_pack(&cfg, &d, &out).unwrap();
        assert_eq!(nem_path, out.join("SYSTEM/ctestdrv.nem"));
        let bytes = std::fs::read(&nem_path).unwrap();
        assert_eq!(&bytes[0..4], b"NEM3");
        assert!(stats.file_size > 0);
        assert!(!out.join("SYSTEM/ctestdrv.o").exists(), "temporary .o removed");

        // A failing rebuild removes the previous .nem instead of leaving it stale.
        std::fs::write(d.join("src/lib.rs"), "this is not valid rust !!!").unwrap();
        assert!(compile_and_pack(&cfg, &d, &out).is_err());
        assert!(!nem_path.exists(), "stale .nem removed on failed compile");

        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn image_sources_prefer_fresh_and_sort_deterministically() {
        let root = temp_dir("root");
        let out = temp_dir("out");
        for (dir, extra) in [
            ("b_drv", "[package.metadata.nem]\ncategory = \"boot\"\nname = \"bbb\"\n"),
            ("a_drv", "[package.metadata.nem]\ncategory = \"system\"\nname = \"aaa\"\n"),
        ] {
            let p = root.join("drivers").join(dir);
            std::fs::create_dir_all(&p).unwrap();
            write_manifest(&p, extra);
        }
        let disc = Discovery {
            kernel: None,
            bootloader: None,
            user_bins: vec![],
            nxl_libs: vec![],
            nem_drivers: vec![
                Project {
                    name: "b_drv".into(),
                    kind: crate::discovery::ProjectKind::NemDriver,
                    path: root.join("drivers/b_drv"),
                    cargo_toml: Some(root.join("drivers/b_drv/Cargo.toml")),
                },
                Project {
                    name: "a_drv".into(),
                    kind: crate::discovery::ProjectKind::NemDriver,
                    path: root.join("drivers/a_drv"),
                    cargo_toml: Some(root.join("drivers/a_drv/Cargo.toml")),
                },
            ],
            tools: vec![],
        };

        // Only stale fallback exists for aaa; fresh exists for both.
        let fb = root.join("data/nem_bin/SYSTEM/aaa.nem");
        std::fs::create_dir_all(fb.parent().unwrap()).unwrap();
        std::fs::write(&fb, b"stale").unwrap();
        let fresh_bbb = out.join("BOOT/bbb.nem");
        std::fs::create_dir_all(fresh_bbb.parent().unwrap()).unwrap();
        std::fs::write(&fresh_bbb, b"fresh-bbb").unwrap();
        let fresh_aaa = out.join("SYSTEM/aaa.nem");
        std::fs::create_dir_all(fresh_aaa.parent().unwrap()).unwrap();
        std::fs::write(&fresh_aaa, b"fresh-aaa").unwrap();

        let files = image_driver_sources(&root, &disc, &out).unwrap();
        assert_eq!(files.len(), 2);
        assert_eq!(files[0].0, "/NeoDOS/System/drivers/aaa.nem");
        assert_eq!(files[0].1, fresh_aaa);
        assert_eq!(files[1].0, "/NeoDOS/System/drivers/bbb.nem");
        assert_eq!(files[1].1, fresh_bbb);

        assert!(!all_outputs_exist(&disc, &out.join("nonexistent")));
        assert!(all_outputs_exist(&disc, &out));

        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(&out);
    }
}
