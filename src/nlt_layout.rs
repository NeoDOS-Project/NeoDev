use std::path::{Path, PathBuf};

/// One NLT source catalog discovered in the tree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NltSource {
    pub app: String,
    pub lang: String,
    pub path: PathBuf,
    /// Legacy `data/locale/<lang>/<app>.toml` source: also mirror the compiled
    /// `.nlt` next to the TOML so older `embed_catalogs!` macros keep working.
    pub legacy: bool,
}

/// Output path for a compiled catalog: `target/nlt/<lang>/<app>.nlt`.
pub fn compiled_nlt_path(root: &Path, lang: &str, app: &str) -> PathBuf {
    root.join("target")
        .join("nlt")
        .join(lang)
        .join(format!("{}.nlt", app))
}

fn push_unique(out: &mut Vec<NltSource>, src: NltSource) {
    if !out
        .iter()
        .any(|s| s.app == src.app && s.lang == src.lang)
    {
        out.push(src);
    }
}

fn toml_files_with_stems(dir: &Path) -> Vec<(String, PathBuf)> {
    let mut out = Vec::new();
    if let Ok(entries) = std::fs::read_dir(dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_file() || path.extension().and_then(|e| e.to_str()) != Some("toml") {
                continue;
            }
            if let Some(stem) = path.file_stem().and_then(|s| s.to_str()) {
                if !stem.is_empty() {
                    out.push((stem.to_string(), path));
                }
            }
        }
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out
}

fn subdirs(dir: &Path) -> Vec<(String, PathBuf)> {
    let mut out = Vec::new();
    if let Ok(entries) = std::fs::read_dir(dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_dir() {
                continue;
            }
            if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
                if !name.is_empty() {
                    out.push((name.to_string(), path));
                }
            }
        }
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out
}

/// Discover NLT sources in per-app `userbin/<app>/locale/<lang>.toml`,
/// `tools/<app>/locale/<lang>.toml` and legacy `data/locale/<lang>/<app>.toml`.
///
/// Per-app sources win over legacy `data/locale` when both define `(lang, app)`.
/// Result is sorted by `(lang, app)` for deterministic output.
pub fn discover_nlt_sources(root: &Path) -> Vec<NltSource> {
    let mut out = Vec::new();
    for group in ["userbin", "tools"] {
        for (app, app_dir) in subdirs(&root.join(group)) {
            for (lang, path) in toml_files_with_stems(&app_dir.join("locale")) {
                push_unique(
                    &mut out,
                    NltSource {
                        app: app.clone(),
                        lang,
                        path,
                        legacy: false,
                    },
                );
            }
        }
    }

    for (lang, lang_dir) in subdirs(&root.join("data").join("locale")) {
        for (app, path) in toml_files_with_stems(&lang_dir) {
            push_unique(
                &mut out,
                NltSource {
                    app,
                    lang: lang.clone(),
                    path,
                    legacy: true,
                },
            );
        }
    }

    out.sort_by(|a, b| (&a.lang, &a.app).cmp(&(&b.lang, &b.app)));
    out
}

/// Compiled `.nlt` catalogs available for `app`, as `(lang, path)` sorted by
/// language. Prefers `target/nlt/<lang>/<app>.nlt` and falls back to legacy
/// `data/locale/<lang>/<app>.nlt` for languages not present in `target/nlt`.
pub fn available_nlt_catalogs(root: &Path, app: &str) -> Vec<(String, PathBuf)> {
    let mut out: Vec<(String, PathBuf)> = Vec::new();
    for (lang, lang_dir) in subdirs(&root.join("target").join("nlt")) {
        let p = lang_dir.join(format!("{}.nlt", app));
        if p.is_file() {
            out.push((lang, p));
        }
    }
    for (lang, lang_dir) in subdirs(&root.join("data").join("locale")) {
        if out.iter().any(|(l, _)| l == &lang) {
            continue;
        }
        let p = lang_dir.join(format!("{}.nlt", app));
        if p.is_file() {
            out.push((lang, p));
        }
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out
}

/// Language directories holding compiled `.nlt` files (`target/nlt/<lang>` plus
/// any legacy `data/locale/<lang>` not already present in `target/nlt`).
pub fn compiled_locale_dirs(root: &Path) -> Vec<(String, PathBuf)> {
    let mut out = subdirs(&root.join("target").join("nlt"));
    for (lang, path) in subdirs(&root.join("data").join("locale")) {
        if !out.iter().any(|(l, _)| l == &lang) {
            out.push((lang, path));
        }
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn temp_root(tag: &str) -> PathBuf {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let p = std::env::temp_dir().join(format!(
            "neodev-nlt-layout-{}-{}-{}",
            std::process::id(),
            tag,
            n
        ));
        let _ = std::fs::remove_dir_all(&p);
        std::fs::create_dir_all(&p).unwrap();
        p
    }

    fn write_file(path: &Path, content: &str) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, content).unwrap();
    }

    #[test]
    fn discovers_userbin_and_tools_sources_and_legacy_fallback() {
        let root = temp_root("discover");
        write_file(&root.join("userbin/neoedit/locale/es-ES.toml"), "a=1");
        write_file(&root.join("userbin/neoedit/locale/en-US.toml"), "a=1");
        write_file(&root.join("tools/neolocale/locale/en-US.toml"), "a=1");
        write_file(&root.join("data/locale/en-US/legacyapp.toml"), "a=1");
        // Same (lang, app) in legacy data/locale is shadowed by per-app source.
        write_file(&root.join("data/locale/en-US/neoedit.toml"), "a=1");
        // Non-toml files and nested non-locale dirs are ignored.
        write_file(&root.join("userbin/neoedit/locale/notes.txt"), "x");
        write_file(&root.join("data/locale/en-US/neoshell.toml"), "a=1");

        let srcs = discover_nlt_sources(&root);
        let keys: Vec<(&str, &str, bool)> = srcs
            .iter()
            .map(|s| (s.lang.as_str(), s.app.as_str(), s.legacy))
            .collect();
        assert_eq!(
            keys,
            vec![
                ("en-US", "legacyapp", true),
                ("en-US", "neoedit", false),
                ("en-US", "neolocale", false),
                ("en-US", "neoshell", true),
                ("es-ES", "neoedit", false),
            ]
        );
        assert_eq!(
            srcs[1].path,
            root.join("userbin/neoedit/locale/en-US.toml")
        );
        assert_eq!(
            srcs[2].path,
            root.join("tools/neolocale/locale/en-US.toml")
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn available_catalogs_prefers_target_nlt_and_merges_missing_legacy_langs() {
        let root = temp_root("avail");
        write_file(
            &root.join("target/nlt/en-US/demo.nlt"),
            "new-en",
        );
        write_file(&root.join("data/locale/en-US/demo.nlt"), "old-en");
        write_file(&root.join("data/locale/es-ES/demo.nlt"), "old-es");

        let found = available_nlt_catalogs(&root, "demo");
        assert_eq!(
            found,
            vec![
                ("en-US".into(), compiled_nlt_path(&root, "en-US", "demo")),
                (
                    "es-ES".into(),
                    root.join("data/locale/es-ES/demo.nlt")
                ),
            ]
        );
        assert_eq!(available_nlt_catalogs(&root, "missing"), Vec::new());
        let _ = std::fs::remove_dir_all(&root);
    }
}
