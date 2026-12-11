//! R-language slice of scrutin: tool plugins (testthat, tinytest,
//! pointblank, validate), the jarl linter plugin, the dep-map cache loader
//! (`depmap`), and the embedded R worker companion script.
//!
//! The four test/validation tool plugins are instantiated via the
//! data-driven [`RPlugin`] struct. jarl is structurally different (linter,
//! command-mode, custom actions) and keeps its own `Plugin` impl.
//!
//! Dependency mapping is handled by runtime instrumentation in the R runner
//! scripts (`trace()` on package functions). The `depmap` module loads the
//! cached map; it is populated incrementally by the engine as tests run.

use std::path::Path;
use std::sync::Arc;

use serde::{Deserialize, Serialize};

use crate::analysis::walk;
use crate::engine::protocol::Outcome;
use crate::project::plugin::Plugin;

pub mod depmap;
pub mod jarl;

/// How an R suite makes the package under test available to its workers.
///
/// - `LoadAll` (default): `pkgload::load_all()` per worker. Fast inner loop,
///   reflects current source. Requires a working compile toolchain.
/// - `Install`: `R CMD INSTALL` once into a temp library before workers
///   spawn; workers then `library(pkg)`. The right choice for packages with
///   non-trivial `src/` whose tests are designed against the installed
///   package (e.g. RcppArmadillo's tinytest). Watch mode is silently
///   downgraded to one-shot when this strategy is active.
/// - `Library`: workers just `library(pkg)`; assumes the package is already
///   installed somewhere on `.libPaths()`. No compile, no install.
/// - `None`: skip package loading entirely. For tests that import nothing
///   from the package under test.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum LoadStrategy {
    #[default]
    LoadAll,
    Install,
    Library,
    None,
}

impl LoadStrategy {
    /// Value passed to the worker via `SCRUTIN_LOAD_STRATEGY`. Matches the
    /// strings `runner_r.R::load_package()` checks. `Install` is reported
    /// to the worker as `library` because the install is performed host-side
    /// before spawn; the worker only needs to call `library(pkg)`.
    pub fn worker_env_value(self) -> &'static str {
        match self {
            LoadStrategy::LoadAll => "load_all",
            LoadStrategy::Install | LoadStrategy::Library => "library",
            LoadStrategy::None => "none",
        }
    }
}

/// Resolve the effective load strategy for a suite. When `explicit` is
/// `Some`, it wins unconditionally. When `None`, auto-detect by inspecting
/// the suite root: if the R package declares compiled code (via
/// `NeedsCompilation: yes` in DESCRIPTION or by having C/C++/Fortran sources
/// under `src/`), choose `Install`; otherwise `LoadAll`.
pub fn resolve_r_load(explicit: Option<LoadStrategy>, suite_root: &Path) -> LoadStrategy {
    explicit.unwrap_or_else(|| {
        if r_needs_compilation(suite_root) {
            LoadStrategy::Install
        } else {
            LoadStrategy::LoadAll
        }
    })
}

/// Return `true` when the R package at `root` requires a compiled `src/`.
/// Checks `DESCRIPTION: NeedsCompilation: yes` first (authoritative), then
/// falls back to the physical presence of C/C++/Fortran files in `src/`.
pub fn r_needs_compilation(root: &Path) -> bool {
    let desc = root.join("DESCRIPTION");
    if let Ok(contents) = std::fs::read_to_string(&desc) {
        for line in contents.lines() {
            if let Some(rest) = line.strip_prefix("NeedsCompilation:") {
                return rest.trim().eq_ignore_ascii_case("yes");
            }
        }
    }
    let src = root.join("src");
    if src.is_dir() {
        if let Ok(entries) = std::fs::read_dir(&src) {
            for entry in entries.flatten() {
                if let Some(ext) = entry.path().extension().and_then(|e| e.to_str()) {
                    if matches!(ext, "c" | "cpp" | "cc" | "cxx" | "f" | "f90" | "f95" | "f03") {
                        return true;
                    }
                }
            }
        }
    }
    false
}

/// Every R plugin compiled into the binary. Called by the central plugin
/// registry in `project::plugin::all_plugins()`.
///
/// Per-tool runner scripts are assembled at compile time by concatenating
/// the shared infrastructure (`runner_r.R`) with the tool-specific body.
/// Users who customise a runner via config get a single self-contained
/// file: no surrounding `source()` dance, no hidden dependency on a sibling
/// script on disk.
pub fn plugins() -> Vec<Arc<dyn Plugin>> {
    const TINYTEST: &str = concat!(
        include_str!("runner_r.R"),
        "\n",
        include_str!("runner_tinytest.R"),
    );
    const TESTTHAT: &str = concat!(
        include_str!("runner_r.R"),
        "\n",
        include_str!("runner_testthat.R"),
    );
    const POINTBLANK: &str = concat!(
        include_str!("runner_r.R"),
        "\n",
        include_str!("runner_pointblank.R"),
    );
    const VALIDATE: &str = concat!(
        include_str!("runner_r.R"),
        "\n",
        include_str!("runner_validate.R"),
    );
    vec![
        Arc::new(RPlugin {
            name: "tinytest",
            detect_dir: "inst/tinytest",
            test_dir: "inst/tinytest",
            runner_script: TINYTEST,
            supported_outcomes: &[Outcome::Pass, Outcome::Fail, Outcome::Error, Outcome::Skip],
            subject_label: "test",
        }),
        Arc::new(RPlugin {
            name: "testthat",
            detect_dir: "tests/testthat",
            test_dir: "tests/testthat",
            runner_script: TESTTHAT,
            supported_outcomes: &[Outcome::Pass, Outcome::Fail, Outcome::Error, Outcome::Skip],
            subject_label: "test",
        }),
        Arc::new(RPlugin {
            name: "pointblank",
            detect_dir: "tests/pointblank",
            test_dir: "tests/pointblank",
            runner_script: POINTBLANK,
            supported_outcomes: &[Outcome::Pass, Outcome::Fail, Outcome::Error, Outcome::Warn],
            subject_label: "step",
        }),
        Arc::new(jarl::plugin::JarlPlugin),
        Arc::new(RPlugin {
            name: "validate",
            detect_dir: "tests/validate",
            test_dir: "tests/validate",
            runner_script: VALIDATE,
            supported_outcomes: &[Outcome::Pass, Outcome::Fail, Outcome::Error, Outcome::Warn],
            subject_label: "rule",
        }),
    ]
}

// ── Data-driven R plugin ──────────────────────────────────────────────────
//
// testthat, tinytest, pointblank, and validate differ only in their
// detect/test directory, runner script, supported outcomes, and subject
// label. Everything else (package-name parsing, file predicates,
// subprocess command shape, env vars, noise filtering) is identical.

/// A data-driven R plugin. Covers testthat, tinytest, pointblank, and
/// validate. jarl is structurally different and has its own impl.
pub struct RPlugin {
    pub name: &'static str,
    /// Directory whose existence (alongside DESCRIPTION) triggers detection.
    pub detect_dir: &'static str,
    pub test_dir: &'static str,
    pub runner_script: &'static str,
    pub supported_outcomes: &'static [Outcome],
    pub subject_label: &'static str,
}

impl Plugin for RPlugin {
    fn name(&self) -> &'static str {
        self.name
    }
    fn language(&self) -> &'static str {
        "r"
    }
    fn detect(&self, root: &Path) -> bool {
        root.join("DESCRIPTION").is_file() && root.join(self.detect_dir).is_dir()
    }
    fn subprocess_cmd(&self, _root: &Path, runner_path: &str) -> Vec<String> {
        r_subprocess_cmd(runner_path)
    }
    fn runner_script(&self) -> &'static str {
        self.runner_script
    }
    fn script_extension(&self) -> &'static str {
        "R"
    }
    fn project_name(&self, root: &Path) -> String {
        parse_r_package_name(root)
    }
    fn project_version(&self, root: &Path) -> Option<String> {
        parse_r_package_version(root)
    }
    fn tool_version(&self, root: &Path) -> Option<String> {
        r_package_version(root, self.name)
    }
    fn default_run(&self) -> Vec<String> {
        vec![
            format!("{}/**/test-*.R", self.test_dir),
            format!("{}/**/test_*.R", self.test_dir),
            format!("{}/**/test-*.r", self.test_dir),
        ]
    }
    fn default_watch(&self) -> Vec<String> {
        vec!["R/**/*.R".into(), "R/**/*.r".into()]
    }
    fn is_test_file(&self, path: &Path) -> bool {
        is_r_test_path(path)
    }
    fn is_source_file(&self, path: &Path) -> bool {
        is_r_source_path(path)
    }
    fn test_file_candidates(&self, stem: &str) -> Vec<String> {
        vec![
            format!("test-{stem}.R"),
            format!("test_{stem}.R"),
            format!("test-{stem}.r"),
        ]
    }
    fn env_vars(&self, root: &Path) -> Vec<(String, String)> {
        r_env_vars(self.name, root)
    }
    fn is_noise_line(&self, line: &str) -> bool {
        r_is_noise_line(line)
    }
    fn supported_outcomes(&self) -> &'static [Outcome] {
        self.supported_outcomes
    }
    fn subject_label(&self) -> &'static str {
        self.subject_label
    }
}

// ── Shared R plugin helpers ───────────────────────────────────────────────

pub(crate) fn parse_r_package_name(root: &Path) -> String {
    let desc = root.join("DESCRIPTION");
    if let Ok(contents) = std::fs::read_to_string(&desc) {
        for line in contents.lines() {
            if let Some(rest) = line.strip_prefix("Package:") {
                return rest.trim().to_string();
            }
        }
    }
    root.file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("<unknown>")
        .to_string()
}

/// Parse the `Version:` field from a package's DESCRIPTION file.
/// Returns `None` when DESCRIPTION is missing or lacks a Version line.
pub(crate) fn parse_r_package_version(root: &Path) -> Option<String> {
    let contents = std::fs::read_to_string(root.join("DESCRIPTION")).ok()?;
    for line in contents.lines() {
        if let Some(rest) = line.strip_prefix("Version:") {
            let v = rest.trim();
            if !v.is_empty() {
                return Some(v.to_string());
            }
        }
    }
    None
}

/// Query the installed version of an R package by shelling out to R. Uses
/// the same env (R_LIBS_USER etc.) as the test runners so we hit whichever
/// library the tests will actually use. Any error (R not installed, package
/// not installed, non-UTF8 output) returns `None`: tool version is metadata,
/// not a correctness dependency.
pub(crate) fn r_package_version(root: &Path, pkg_name: &str) -> Option<String> {
    use std::process::Command;
    let expr = format!("cat(as.character(packageVersion(\"{}\")))", pkg_name);
    let mut cmd = Command::new("R");
    cmd.arg("--no-save")
        .arg("--no-restore")
        .arg("-s")
        .arg("-e")
        .arg(&expr);
    for (k, v) in r_env_vars(pkg_name, root) {
        cmd.env(k, v);
    }
    let out = cmd.output().ok()?;
    if !out.status.success() {
        return None;
    }
    let s = String::from_utf8(out.stdout).ok()?;
    let trimmed = s.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

pub(crate) fn is_r_test_filename(name: &str) -> bool {
    // Extension check is case-insensitive (`.R` and `.r` both legal); the
    // prefix check is case-sensitive because every R tool convention
    // uses lowercase `test-` / `test_`.
    let has_r_ext = name.ends_with(".R") || name.ends_with(".r");
    has_r_ext && (name.starts_with("test-") || name.starts_with("test_"))
}

pub(crate) fn is_r_test_path(path: &std::path::Path) -> bool {
    path.file_name()
        .and_then(|n| n.to_str())
        .is_some_and(is_r_test_filename)
}

pub(crate) fn is_r_source_path(path: &std::path::Path) -> bool {
    walk::has_extension(path, &["r"])
}

/// R startup chatter that isn't useful in the log pane: S4 generic masking
/// notices and the "Creating a generic function" / "in method for" / "Found
/// more than one class" follow-ups. All R plugins share this filter via
/// `Plugin::is_noise_line`.
const R_NOISE_PREFIXES: &[&str] = &[
    "Creating a generic function",
    "Creating a new generic function",
    "in method for",
    "Found more than one class",
];

pub(crate) fn r_is_noise_line(line: &str) -> bool {
    let t = line.trim_start();
    R_NOISE_PREFIXES.iter().any(|p| t.starts_with(p))
}

pub(crate) fn r_env_vars(tool: &str, root: &std::path::Path) -> Vec<(String, String)> {
    vec![
        ("SCRUTIN_TOOL".into(), tool.into()),
        ("SCRUTIN_PKG_DIR".into(), root.to_string_lossy().into_owned()),
    ]
}

pub(crate) fn r_subprocess_cmd(runner_path: &str) -> Vec<String> {
    vec![
        "Rscript".into(),
        "--vanilla".into(),
        runner_path.into(),
    ]
}


/// Build the `R_LIBS` value that puts `lib` ahead of every other library
/// while keeping the caller's existing `R_LIBS` entries. Used to expose the
/// temp library from a pre-pool `R CMD INSTALL` to workers.
///
/// `R_LIBS` (not `R_LIBS_USER`) on purpose: overriding `R_LIBS_USER`
/// replaces the user's personal library, so packages installed only there
/// (tinytest, testthat, pkgload, ...) vanish from the worker's
/// `.libPaths()`. `R_LIBS` entries are prepended to the search path and the
/// user and site libraries stay visible behind them.
pub fn prepend_r_libs(lib: &Path, existing: Option<&std::ffi::OsStr>) -> std::ffi::OsString {
    let mut paths: Vec<std::path::PathBuf> = vec![lib.to_path_buf()];
    if let Some(existing) = existing {
        paths.extend(std::env::split_paths(existing).filter(|p| !p.as_os_str().is_empty()));
    }
    // Library paths never contain the separator in practice; fall back to
    // the temp lib alone rather than dropping it.
    std::env::join_paths(&paths).unwrap_or_else(|_| lib.as_os_str().to_owned())
}

#[cfg(test)]
mod r_libs_tests {
    use super::prepend_r_libs;
    use std::ffi::OsStr;
    use std::path::{Path, PathBuf};

    fn split(v: &OsStr) -> Vec<PathBuf> {
        std::env::split_paths(v).collect()
    }

    #[test]
    fn no_existing_r_libs_yields_temp_lib_only() {
        let v = prepend_r_libs(Path::new("/tmp/scrutin-r-lib-x"), None);
        assert_eq!(split(&v), vec![PathBuf::from("/tmp/scrutin-r-lib-x")]);
    }

    #[test]
    fn existing_r_libs_kept_behind_temp_lib() {
        let existing = std::env::join_paths(["/a/lib", "/b/lib"]).unwrap();
        let v = prepend_r_libs(Path::new("/tmp/t"), Some(&existing));
        assert_eq!(
            split(&v),
            vec![PathBuf::from("/tmp/t"), PathBuf::from("/a/lib"), PathBuf::from("/b/lib")]
        );
    }

    #[test]
    fn empty_existing_r_libs_ignored() {
        let v = prepend_r_libs(Path::new("/tmp/t"), Some(OsStr::new("")));
        assert_eq!(split(&v), vec![PathBuf::from("/tmp/t")]);
    }
}
