use crate::config::Config;
use crate::discovery::Discovery;
use crate::nxe_meta;
use crate::report;
use anyhow::{Context, Result};
use colored::*;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Instant;

pub struct BuildReport {
    pub kernel: Option<bool>,
    pub bootloader: Option<bool>,
    pub user_bins: Vec<(String, bool)>,
    pub nxl_libs: Vec<(String, bool)>,
    pub nem_drivers: Vec<(String, bool)>,
    pub duration: std::time::Duration,
}

impl BuildReport {
    /// Human-readable list of failed components. In `build_all` reports,
    /// `None` for kernel/bootloader means the build step returned an error
    /// (`.ok()` collapsed `Result<bool>`), which is also a failure.
    pub fn failures(&self) -> Vec<String> {
        let mut failures = Vec::new();
        match self.kernel {
            Some(true) => {}
            Some(false) => failures.push("kernel".to_string()),
            None => failures.push("kernel (build error)".to_string()),
        }
        match self.bootloader {
            Some(true) => {}
            Some(false) => failures.push("bootloader".to_string()),
            None => failures.push("bootloader (build error)".to_string()),
        }
        for (kind, items) in [
            ("userbin", &self.user_bins),
            ("nxl", &self.nxl_libs),
            ("nem", &self.nem_drivers),
        ] {
            for (name, ok) in items {
                if !ok {
                    failures.push(format!("{kind}:{name}"));
                }
            }
        }
        failures
    }

    pub fn is_success(&self) -> bool {
        self.failures().is_empty()
    }
}

pub fn build_kernel(cfg: &Config, disc: &Discovery) -> Result<bool> {
    let kernel = disc.kernel.as_ref().context("Kernel project not found")?;
    let start = Instant::now();
    println!("{} Building kernel...", "[*]".bold().cyan());

    let status = Command::new("cargo")
        .args(["+nightly", "build", "--target", &cfg.kernel_target, "--release"])
        .current_dir(&kernel.path)
        .status()
        .context("Failed to run cargo build for kernel")?;

    let mut ok = status.success();
    if ok {
        let src = kernel.path.join("target").join(&cfg.kernel_target).join("release").join("neodos_kernel");
        let dst = cfg.neodos_root.join("kernel.elf");
        if !src.exists() {
            eprintln!("  {} Kernel binary not found at {}", "[✗]".bold().red(), src.display());
            ok = false;
        } else {
            std::fs::copy(&src, &dst).context("Failed to copy kernel ELF")?;
            // The boot image and base update package use the stripped ELF
            // (~5.5 MB vs ~49 MB with DWARF); the target/ copy keeps symbols
            // for debugging. `.neodos.boot` is a non-debug section and stays.
            let strip = std::process::Command::new("objcopy")
                .args(["--strip-debug"])
                .arg(&dst)
                .status();
            match strip {
                Ok(st) if st.success() => {}
                _ => println!("  [!] objcopy --strip-debug unavailable; keeping debug sections"),
            }
            println!("{} Kernel ELF: {} ({})", "[✓]".bold().green(), dst.display(), report::fmt_size(std::fs::metadata(&dst)?.len()));
        }
    }
    let elapsed = start.elapsed();
    println!("{} Kernel build took {:.1}s", if ok { "[✓]".bold().green() } else { "[✗]".bold().red() }, elapsed.as_secs_f64());
    Ok(ok)
}

pub fn build_bootloader(cfg: &Config, disc: &Discovery) -> Result<bool> {
    let bl = disc.bootloader.as_ref().context("Bootloader project not found")?;
    let start = Instant::now();
    println!("{} Building bootloader...", "[*]".bold().cyan());

    let status = Command::new("cargo")
        .args(["build", "--target", &cfg.bootloader_target, "--release"])
        .current_dir(&bl.path)
        .status()
        .context("Failed to run cargo build for bootloader")?;

    let mut ok = status.success();
    if ok {
        let src = bl.path.join("target").join(&cfg.bootloader_target).join("release").join("neodos_bootloader.efi");
        let dst = cfg.neodos_root.join("bootloader.efi");
        if !src.exists() {
            eprintln!("  {} Bootloader binary not found at {}", "[✗]".bold().red(), src.display());
            ok = false;
        } else {
            std::fs::copy(&src, &dst).context("Failed to copy bootloader EFI")?;
            println!("{} Bootloader: {} ({})", "[✓]".bold().green(), dst.display(), report::fmt_size(std::fs::metadata(&dst)?.len()));
        }
    }
    let elapsed = start.elapsed();
    println!("{} Bootloader build took {:.1}s", if ok { "[✓]".bold().green() } else { "[✗]".bold().red() }, elapsed.as_secs_f64());
    Ok(ok)
}

pub fn build_user_bins(cfg: &Config, disc: &Discovery) -> Result<Vec<(String, bool)>> {
    let start = Instant::now();
    println!("{} Building user-mode binaries (NXE)...", "[*]".bold().cyan());
    let arch = cfg
        .kernel_target
        .split('-')
        .next()
        .unwrap_or("x86_64")
        .to_string();

    let mut results = vec![];
    for project in &disc.user_bins {
        print!("  {:20} ", project.name);
        std::io::Write::flush(&mut std::io::stdout())?;

        let status = Command::new("cargo")
            .args(["build", "--release"])
            .current_dir(&project.path)
            .status()
            .with_context(|| format!("Failed to build {}", project.name))?;

        let mut ok = status.success();
        if ok {
            let src = project.path.join("target").join("x86_64-unknown-none").join("release").join(&project.name);
            let dst = project.path.parent().unwrap().join(format!("{}.nxe", project.name));
            if src.exists() {
                // `.note.neodos` comes from Cargo.toml, never from hand-kept
                // constants (NeoDOS #86). The note lives outside every PT_LOAD,
                // so the kernel loader does not see it.
                let manifest = project
                    .cargo_toml
                    .clone()
                    .unwrap_or_else(|| project.path.join("Cargo.toml"));
                let res: Result<String> = (|| {
                    std::fs::copy(&src, &dst)?;
                    Ok(match nxe_meta::inject_manifest(&dst, &manifest, &arch)? {
                        Some(outcome) => format!("[{outcome}]"),
                        None => "[metadata disabled]".to_string(),
                    })
                })();
                match res {
                    Ok(msg) => println!("{} {}", "[OK]".bold().green(), msg),
                    Err(err) => {
                        println!("{} [FAIL: {err:#}]", "[✗]".bold().red());
                        ok = false;
                    }
                }
            } else {
                println!("{} [binary not found]", "[FAIL]".bold().red());
                ok = false;
            }
        } else {
            println!("{}", "[FAIL]".bold().red());
        }
        results.push((project.name.clone(), ok));
    }
    if results.iter().all(|(_, ok)| *ok) {
        println!("{} User binaries built in {:.1}s", "[✓]".bold().green(), start.elapsed().as_secs_f64());
    } else {
        println!("{} User binary build finished with failures in {:.1}s", "[✗]".bold().red(), start.elapsed().as_secs_f64());
    }
    Ok(results)
}

pub fn build_nxl_libs(disc: &Discovery) -> Result<Vec<(String, bool)>> {
    let start = Instant::now();
    println!("{} Building NXL shared libraries...", "[*]".bold().cyan());

    let mut results = vec![];
    for project in &disc.nxl_libs {
        print!("  {:20} ", project.name);
        std::io::Write::flush(&mut std::io::stdout())?;

        let status = Command::new("cargo")
            .args(["build", "--release"])
            .current_dir(&project.path)
            .status()
            .with_context(|| format!("Failed to build NXL {}", project.name))?;

        let mut ok = status.success();
        if ok {
            let bin_name = project.path.file_name().unwrap_or_default().to_string_lossy().to_string();
            let src = project.path.join("target").join("x86_64-unknown-none").join("release").join(&bin_name);
            let nxl_name = match project.name.as_str() {
                "libneodos" => "libneodos.nxl".to_string(),
                "libmath" => "libmath.nxl".to_string(),
                "libconsole" => "console.nxl".to_string(),
                "libnet" => "net.nxl".to_string(),
                "libi18n" => "i18n.nxl".to_string(),
                _ => format!("{}.nxl", project.name),
            };
            let dst = project.path.parent().unwrap().join(&nxl_name);
            if src.exists() {
                match std::fs::copy(&src, &dst) {
                    Ok(_) => println!("{} [OK] ({})", "[✓]".bold().green(), report::fmt_size(std::fs::metadata(&dst)?.len())),
                    Err(err) => {
                        println!("{} [FAIL - copy failed: {err}]", "[✗]".bold().red());
                        ok = false;
                    }
                }
            } else {
                println!("{} [FAIL - binary not found]", "[✗]".bold().red());
                ok = false;
            }
        } else {
            println!("{}", "[FAIL]".bold().red());
        }
        results.push((project.name.clone(), ok));
    }
    let elapsed = start.elapsed().as_secs_f64();
    if results.iter().all(|(_, ok)| *ok) {
        println!("{} NXL libraries built in {:.1}s", "[✓]".bold().green(), elapsed);
    } else {
        println!("{} NXL library build finished with failures in {:.1}s", "[✗]".bold().red(), elapsed);
    }
    Ok(results)
}

pub fn build_nem_drivers(disc: &Discovery) -> Result<Vec<(String, bool)>> {
    crate::nem::build_drivers(disc, &crate::nem::out_root())
}

/// Ensure NEM drivers are built into this process's per-run output directory.
///
/// The image builder prefers fresh per-process `.nem` files and only falls
/// back to `data/nem_bin/**` when drivers were not rebuilt (`--no-build`).
/// An image build that asks for drivers must fail rather than silently package
/// stale drivers (NeoDOS #491). Idempotent within a process.
pub fn ensure_nem_drivers(disc: &Discovery) -> Result<()> {
    let out = crate::nem::out_root();
    if crate::nem::all_outputs_exist(disc, &out) {
        return Ok(());
    }
    let results = build_nem_drivers(disc)?;
    let failed: Vec<&str> = results
        .iter()
        .filter(|(_, ok)| !*ok)
        .map(|(name, _)| name.as_str())
        .collect();
    if !failed.is_empty() {
        anyhow::bail!("NEM driver build failed: {}", failed.join(", "));
    }
    Ok(())
}

fn collect_app_resources(root: &Path, rel: &str, out: &mut Vec<(String, PathBuf)>) {
    let dir = root.join(rel);
    let Ok(read_dir) = std::fs::read_dir(&dir) else { return; };
    let mut entries: Vec<_> = read_dir.filter_map(|e| e.ok()).collect();
    entries.sort_by_key(|e| e.file_name());
    for entry in entries {
        let path = entry.path();
        let child_rel = format!("{}/{}", rel, entry.file_name().to_string_lossy());
        if path.is_dir() {
            collect_app_resources(root, &child_rel, out);
        } else if path.is_file() {
            out.push((child_rel, path));
        }
    }
}

pub fn compile_nlt_files(cfg: &Config) -> Result<()> {
    let nltc_path = cfg.neodos_root.join("tools").join("nltc");
    let nltc_bin = nltc_path.join("target").join("debug").join("nltc");

    if !nltc_bin.exists() {
        println!("  {} Building nltc (NLT compiler)...", "[*]".bold().cyan());
        let status = Command::new("cargo")
            .args(["build"])
            .current_dir(&nltc_path)
            .status()
            .context("Failed to build nltc")?;
        if !status.success() {
            anyhow::bail!("nltc build failed");
        }
    }

    let locale_dir = cfg.neodos_root.join("data").join("locale");
    if !locale_dir.exists() {
        println!("  {} No locale directory found at {}", "[!]".bold().yellow(), locale_dir.display());
        return Ok(());
    }

    for entry in std::fs::read_dir(&locale_dir)? {
        let entry = entry?;
        let lang_dir = entry.path();
        if !lang_dir.is_dir() { continue; }

        let mut compiled = 0;
        for file_entry in std::fs::read_dir(&lang_dir)? {
            let file_entry = file_entry?;
            let path = file_entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("toml") { continue; }

            let mut output = path.to_path_buf();
            output.set_extension("nlt");

            let status = Command::new(&nltc_bin)
                .args([path.to_str().unwrap(), output.to_str().unwrap()])
                .status()
                .with_context(|| format!("Failed to compile NLT: {}", path.display()))?;

            if status.success() {
                compiled += 1;
            } else {
                anyhow::bail!("NLT compilation failed for: {}", path.display());
            }
        }
        if compiled > 0 {
            println!("  {} NLT files compiled for {}", "[✓]".bold().green(), lang_dir.file_name().unwrap().to_string_lossy());
        }
    }
    Ok(())
}

pub fn build_all(cfg: &Config, disc: &Discovery) -> Result<BuildReport> {
    let overall_start = Instant::now();
    ensure_targets(cfg)?;

    println!("{} Compiling NLT translation files...", "[*]".bold().cyan());
    compile_nlt_files(cfg)?;

    let kernel = build_kernel(cfg, disc).ok();
    let bootloader = build_bootloader(cfg, disc).ok();
    let user_bins = build_user_bins(cfg, disc)?;
    let nxl_libs = build_nxl_libs(disc)?;
    let nem_drivers = build_nem_drivers(disc)?;
    if let Err(err) = build_nxp_packages(cfg, disc, true, None) {
        eprintln!("  {} NXP packaging skipped: {:#}", "[!]".bold().yellow(), err);
    }
    let duration = overall_start.elapsed();

    Ok(BuildReport { kernel, bootloader, user_bins, nxl_libs, nem_drivers, duration })
}

fn file_name_of(path: &str) -> &str {
    path.rsplit(['/', '\\']).next().unwrap_or(path)
}

pub struct NxpProject {
    pub name: String,
    pub dir: std::path::PathBuf,
}

pub fn discover_nxp_projects(root: &std::path::Path) -> Vec<NxpProject> {
    let mut projects = Vec::new();

    let userbin_dir = root.join("userbin");
    if userbin_dir.exists() {
        if let Ok(entries) = std::fs::read_dir(&userbin_dir) {
            for entry in entries.flatten() {
                let path = entry.path();
                if !path.is_dir() { continue; }
                let toml_path = path.join("neopkg.toml");
                if toml_path.exists() {
                    let name = path.file_name().unwrap().to_string_lossy().to_string();
                    projects.push(NxpProject { name, dir: path });
                }
            }
        }
    }

    let pkg_dir = root.join("packages");
    if pkg_dir.exists() {
        if let Ok(entries) = std::fs::read_dir(&pkg_dir) {
            for entry in entries.flatten() {
                let path = entry.path();
                if !path.is_dir() { continue; }
                let toml_path = path.join("neopkg.toml");
                if toml_path.exists() {
                    let name = path.file_name().unwrap().to_string_lossy().to_string();
                    if !projects.iter().any(|p| p.name == name) {
                        projects.push(NxpProject { name, dir: path });
                    }
                }
            }
        }
    }

    projects
}

pub fn build_nxp_packages(cfg: &Config, _disc: &Discovery, all: bool, name: Option<&str>) -> Result<()> {
    let projects = discover_nxp_projects(&cfg.neodos_root);
    if projects.is_empty() {
        println!("  {} No NXP projects found (no neopkg.toml files)", "[!]".bold().yellow());
        return Ok(());
    }

    let nxpbuild_manifest = cfg.neodos_root.join("tools").join("nxpbuild").join("Cargo.toml");
    let status = Command::new("cargo")
        .args(["build", "--manifest-path"])
        .arg(&nxpbuild_manifest)
        .status()
        .context("Failed to build nxpbuild")?;
    if !status.success() {
        anyhow::bail!("nxpbuild build failed");
    }
    let nxpbuild = cfg.neodos_root.join("tools").join("nxpbuild").join("target").join("debug").join("nxpbuild");
    if !nxpbuild.exists() {
        anyhow::bail!("nxpbuild binary not found at {}", nxpbuild.display());
    }

    let _ = compile_nlt_files(cfg);
    let sign_key = std::env::var("NEODOS_PACKAGE_KEY")
        .or_else(|_| std::env::var("NEODOS_PACKAGE_KEY_FILE").map(|p| format!("@{}", p)))
        .ok();

    let userbin_dir = cfg.neodos_root.join("userbin");
    let packages_dir = cfg.neodos_root.join("data").join("packages");
    std::fs::create_dir_all(&packages_dir)?;

    let mut built = 0;
    for project in &projects {
        if let Some(n) = name {
            if project.name != n { continue; }
        }
        if !all && !project.dir.starts_with(&userbin_dir) {
            continue;
        }

        let toml_path = project.dir.join("neopkg.toml");
        let meta: toml::Value = toml::from_str(&std::fs::read_to_string(&toml_path)?)?;
        let pkg_name = meta.get("name").and_then(|v| v.as_str()).unwrap_or(&project.name).to_string();
        let pkg_version = meta.get("version").and_then(|v| v.as_str()).unwrap_or("1.0.0").to_string();
        let deps: Vec<String> = meta
            .get("deps")
            .and_then(|v| v.as_array())
            .map(|a| a.iter().filter_map(|x| x.as_str().map(str::to_string)).collect())
            .unwrap_or_default();
        let nxp_output = packages_dir.join(format!("{}.nxp", project.name));
        println!("  building package {} {} -> {}", pkg_name, pkg_version, nxp_output.display());

        let mut cmd = Command::new(&nxpbuild);
        if project.dir.starts_with(&userbin_dir) {
            cmd.arg(&userbin_dir);
            cmd.arg(&pkg_name);
            cmd.arg(&pkg_version);
            cmd.arg(&nxp_output);
            cmd.arg("--manifest").arg(&toml_path);
            cmd.arg("--include").arg(format!("{}.nxe", project.name));
            for locale in ["en-US", "es-ES", "ca-ES"] {
                let src = cfg
                    .neodos_root
                    .join("data")
                    .join("locale")
                    .join(locale)
                    .join(format!("{}.nlt", project.name));
                if src.exists() {
                    cmd.arg("--add").arg(format!(
                        "resources/locale/{}/{}.nlt={}",
                        locale,
                        project.name,
                        src.display()
                    ));
                }
            }
            let mut app_resources = Vec::new();
            collect_app_resources(&project.dir, "resources", &mut app_resources);
            for (rel, path) in app_resources {
                if rel.starts_with("resources/locale/") {
                    continue;
                }
                // Keep multi-megabyte data assets (e.g. shareware IWADs) out of
                // the app package; they stay available as image resources.
                let too_big = std::fs::metadata(&path)
                    .map(|m| m.len() > 1024 * 1024)
                    .unwrap_or(false);
                if too_big {
                    continue;
                }
                cmd.arg("--add").arg(format!("{}={}", rel, path.display()));
            }
        } else {
            cmd.arg(&project.dir);
            cmd.arg(&pkg_name);
            cmd.arg(&pkg_version);
            cmd.arg(&nxp_output);
            cmd.arg("--manifest").arg(&toml_path);
        }
        if let Some(artifact) = meta.get("artifact").and_then(|v| v.as_str()) {
            let src = project.dir.join(artifact);
            let src = std::fs::canonicalize(&src)
                .with_context(|| format!("missing artifact for {}: {}", project.name, src.display()))?;
            let dest = meta
                .get("file")
                .and_then(|v| v.as_str())
                .unwrap_or_else(|| file_name_of(artifact));
            cmd.arg("--add").arg(format!("{}={}", dest, src.display()));
        }
        for dep in &deps {
            cmd.arg("--dep").arg(dep);
        }
        if let Some(key) = &sign_key {
            cmd.arg("--sign-key").arg(key);
        }
        let status = cmd
            .status()
            .with_context(|| format!("Failed to run nxpbuild for {}", project.name))?;
        if status.success() {
            built += 1;
        } else {
            println!("  {} package {} failed", "[✗]".bold().red(), project.name);
        }
    }

    let mut artifacts: Vec<std::path::PathBuf> = std::fs::read_dir(&packages_dir)?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.extension().and_then(|e| e.to_str()) == Some("nxp"))
        .collect();
    artifacts.sort();
    if !artifacts.is_empty() {
        let index_out = packages_dir.join("index.nxi");
        let mut cmd = Command::new(&nxpbuild);
        cmd.arg("index").arg(&index_out);
        for art in &artifacts {
            cmd.arg(art);
        }
        if let Some(key) = &sign_key {
            cmd.arg("--sign-key").arg(key);
        }
        let status = cmd.status().context("Failed to build repository index")?;
        if !status.success() {
            anyhow::bail!("nxpbuild index failed");
        }
    }
    println!("  {} NXP package(s) built in {}", "[✓]".bold().green(), packages_dir.display());
    let _ = built;
    Ok(())
}

pub fn ensure_targets(cfg: &Config) -> Result<()> {
    for target in [&cfg.bootloader_target, &cfg.kernel_target] {
        let status = Command::new("rustup")
            .args(["target", "add", target])
            .status()
            .context("Failed to run rustup target add")?;
        if !status.success() {
            eprintln!("  Warning: could not verify target {}", target);
        }
    }
    Ok(())
}
#[cfg(test)]
mod tests {
    use super::*;

    fn ok_report() -> BuildReport {
        BuildReport {
            kernel: Some(true),
            bootloader: Some(true),
            user_bins: vec![("neoshell".into(), true)],
            nxl_libs: vec![("libneodos".into(), true)],
            nem_drivers: vec![("acpi".into(), true)],
            duration: std::time::Duration::from_millis(1),
        }
    }

    #[test]
    fn report_failures_empty_when_everything_succeeds() {
        let r = ok_report();
        assert!(r.is_success());
        assert!(r.failures().is_empty());
    }

    #[test]
    fn report_failures_cover_kernel_and_bootloader_statuses() {
        let mut r = ok_report();
        r.kernel = Some(false);
        assert_eq!(r.failures(), vec!["kernel"]);
        r = ok_report();
        r.kernel = None;
        assert!(!r.is_success());
        assert!(r.failures()[0].starts_with("kernel"));
        r = ok_report();
        r.bootloader = Some(false);
        assert_eq!(r.failures(), vec!["bootloader"]);
        r.bootloader = None;
        assert!(!r.is_success());
    }

    #[test]
    fn report_failures_lists_each_failed_component_kind() {
        let mut r = ok_report();
        r.user_bins = vec![("a".into(), true), ("b".into(), false)];
        r.nxl_libs = vec![("libmath".into(), false)];
        r.nem_drivers = vec![("rtc".into(), false)];
        assert_eq!(r.failures(), vec!["userbin:b", "nxl:libmath", "nem:rtc"]);
        assert!(!r.is_success());
    }
}
