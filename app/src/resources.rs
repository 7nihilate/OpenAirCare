//! Where Makepad finds its font files when the app runs on another computer
//! than the one that built it.
//!
//! Makepad loads its fonts from files at run time. A plain `cargo build`
//! records the absolute path of the Makepad checkout in Cargo's cache on the
//! build machine, which exists nowhere else: a copied binary then draws its
//! window with no text at all. Makepad's "packaged" mode reads the same files
//! from `<package root>/<crate>/<path in crate>` instead, for example
//! `resources/makepad_widgets/resources/IBMPlexSans-Text.ttf`.
//!
//! This module switches that mode on when such a directory was shipped with
//! the app (`collect-resources.sh` creates it). A build run from its own
//! source tree has no such directory and keeps reading Cargo's cache.

use std::path::{Path, PathBuf};

/// Overrides the search: the directory that holds `makepad_widgets/`.
const RESOURCES_ENV: &str = "OPENAIRCARE_RESOURCES";

/// Where a system-wide install (the live USB image) keeps them.
const SYSTEM_DIR: &str = "/usr/share/openaircare/resources";

/// A file every screen of the app needs: the UI font.
const PROBE: &str = "makepad_widgets/resources/IBMPlexSans-Text.ttf";

/// The resource directory to use, if one was shipped: the override, then
/// `resources/` beside the program, then the system directory.
pub fn find(env_dir: Option<PathBuf>, exe: Option<&Path>) -> Option<PathBuf> {
    let beside_exe = exe.and_then(Path::parent).map(|dir| dir.join("resources"));
    [env_dir, beside_exe, Some(PathBuf::from(SYSTEM_DIR))]
        .into_iter()
        .flatten()
        .find(|dir| dir.join(PROBE).is_file())
}

/// The package root for this run, or `None` to leave Makepad as built.
/// Has to be applied before the widget library registers: it loads its
/// fonts right then, and a font that failed to load is not tried again.
pub fn package_root() -> Option<String> {
    let exe = std::env::current_exe().ok();
    let dir = find(std::env::var_os(RESOURCES_ENV).map(PathBuf::from), exe.as_deref())?;
    log::info!("fonts and icons from {}", dir.display());
    Some(dir.to_string_lossy().into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("openaircare-res-test-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn add_probe(root: &Path) {
        let file = root.join(PROBE);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(file, b"font").unwrap();
    }

    #[test]
    fn resources_beside_the_program_are_found() {
        let app = temp_dir("beside");
        add_probe(&app.join("resources"));
        assert_eq!(find(None, Some(&app.join("openaircare"))), Some(app.join("resources")));
        std::fs::remove_dir_all(app).unwrap();
    }

    #[test]
    fn the_override_wins_when_it_holds_the_font() {
        let app = temp_dir("override-app");
        add_probe(&app.join("resources"));
        let other = temp_dir("override-other");
        add_probe(&other);
        assert_eq!(find(Some(other.clone()), Some(&app.join("openaircare"))), Some(other.clone()));
        // An override without the font is skipped, not trusted.
        let empty = temp_dir("override-empty");
        assert_eq!(find(Some(empty.clone()), Some(&app.join("openaircare"))), Some(app.join("resources")));
        for dir in [app, other, empty] {
            std::fs::remove_dir_all(dir).unwrap();
        }
    }

    #[test]
    fn a_source_build_is_left_alone() {
        // target/release/ has no resources directory beside the program.
        let app = temp_dir("plain");
        let found = find(None, Some(&app.join("openaircare")));
        // Only a system-wide install on this very machine may answer.
        assert!(found.is_none() || found == Some(PathBuf::from(SYSTEM_DIR)));
        std::fs::remove_dir_all(app).unwrap();
    }
}
