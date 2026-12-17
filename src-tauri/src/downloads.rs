//! Writing downloaded attachments to the Downloads folder (Phase 6, part B).
//!
//! A file name in mail is untrusted: it can climb out of the folder (`../../x`), start with a dot
//! to hide, carry control or direction-changing characters to fake an extension, or be huge.
//! [`clean_file_name`] reduces it to a plain base name. [`save_new_file`] never overwrites a file
//! that exists, writes to a temporary file and renames it, and never makes a file executable.
//! Nothing here opens or runs what it writes. [`folder_to_show`] decides which folder the **Show
//! folder** button may open.
//!
//! Only [`downloads_dir`] needs Tauri; the rest is plain `std`, tested with real temporary folders.

use crate::gmail::Error;
use std::{
    fs::{self, OpenOptions},
    io::{self, Write},
    path::{Path, PathBuf},
    sync::atomic::{AtomicU32, Ordering},
};
use tauri::Manager;

/// Longest file name written, in bytes. Linux allows 255; the rest is room for " (1)" and the like.
const MAX_NAME_BYTES: usize = 200;
/// Longest extension kept when a long name is cut. A longer "extension" is cut with the name.
const MAX_EXTENSION_BYTES: usize = 20;
/// Name used when nothing usable is left of the given one.
const FALLBACK_NAME: &str = "attachment";
/// How many "name (N)" candidates are tried before giving up.
const MAX_COPIES: u32 = 1000;

/// The user's Downloads folder, created if it is missing.
pub fn downloads_dir(app: &tauri::AppHandle) -> Result<PathBuf, Error> {
    let dir = app
        .path()
        .download_dir()
        .map_err(|_| Error::Other("The Downloads folder was not found.".into()))?;
    fs::create_dir_all(&dir)?;
    Ok(dir)
}

/// Characters that are never kept: path separators, characters other systems refuse in a file
/// name, control characters, and the invisible ones that change how text is displayed (they can
/// hide an extension: `invoice\u{202e}fdp.exe` shows as `invoiceexe.pdf`).
fn is_unwanted(c: char) -> bool {
    c.is_control()
        || matches!(c, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|')
        || matches!(c, '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}' | '\u{feff}')
}

/// A safe file name made from the one in the mail: a base name only (everything before the last
/// `/` or `\` is dropped), without control or direction characters, without a leading dot,
/// at most [`MAX_NAME_BYTES`] bytes with its extension kept, and never empty.
pub fn clean_file_name(name: &str) -> String {
    clean_name(name, FALLBACK_NAME)
}

/// [`clean_file_name`] with the name to use when nothing is left.
fn clean_name(name: &str, fallback: &str) -> String {
    let base = name.rsplit(['/', '\\']).next().unwrap_or_default();
    let cleaned: String = base.chars().filter(|c| !is_unwanted(*c)).collect();
    let cleaned = cleaned.trim_start_matches('.').trim().trim_end_matches('.');
    let cleaned = cleaned.trim_end();
    if cleaned.is_empty() {
        return fallback.to_string();
    }
    shorten(cleaned)
}

/// Cuts a name to [`MAX_NAME_BYTES`] at a character boundary, keeping a short extension.
fn shorten(name: &str) -> String {
    if name.len() <= MAX_NAME_BYTES {
        return name.to_string();
    }
    let (stem, extension) = split_extension(name);
    if extension.len() > MAX_EXTENSION_BYTES {
        // Not a real extension: cut the name as it is.
        return cut_at_boundary(name, MAX_NAME_BYTES).trim_end().to_string();
    }
    let stem = cut_at_boundary(stem, MAX_NAME_BYTES - extension.len());
    format!("{}{extension}", stem.trim_end())
}

fn cut_at_boundary(text: &str, max_bytes: usize) -> &str {
    let mut end = max_bytes.min(text.len());
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

/// Splits `report.final.pdf` into (`report.final`, `.pdf`). A name with no dot, or only a dot at
/// the start, has no extension.
fn split_extension(name: &str) -> (&str, &str) {
    match name.rfind('.') {
        Some(at) if at > 0 => name.split_at(at),
        _ => (name, ""),
    }
}

/// Gives each temporary file of this process its own name.
static TEMP_COUNTER: AtomicU32 = AtomicU32::new(0);

/// Writes `bytes` as a new file in `dir` named after `name` (cleaned with [`clean_file_name`])
/// and returns its path. A file that already exists is never touched: the new one is called
/// `name (1).ext`, `name (2).ext`, and so on.
///
/// The name is claimed first with an empty file (`create_new` is atomic, so two saves never
/// choose the same name), the bytes go to a hidden temporary file in the same folder, and the
/// temporary file is renamed over the claimed one. A failure removes both, so no half-written
/// file is ever left under the final name. The file is not executable (`0o644` on Unix).
pub fn save_new_file(dir: &Path, name: &str, bytes: &[u8]) -> io::Result<PathBuf> {
    let name = clean_file_name(name);
    let target = claim_name(dir, &name)?;
    let temp = dir.join(format!(
        ".patra-{}-{}.part",
        std::process::id(),
        TEMP_COUNTER.fetch_add(1, Ordering::Relaxed)
    ));
    let written = write_file(&temp, bytes).and_then(|()| fs::rename(&temp, &target));
    if written.is_err() {
        let _ = fs::remove_file(&temp);
        let _ = fs::remove_file(&target);
    }
    written.map(|()| target)
}

/// Creates an empty file under the first free name: `name`, `name (1)`, `name (2)`, ...
fn claim_name(dir: &Path, name: &str) -> io::Result<PathBuf> {
    let (stem, extension) = split_extension(name);
    for copy in 0..MAX_COPIES {
        let candidate = if copy == 0 {
            name.to_string()
        } else {
            format!("{stem} ({copy}){extension}")
        };
        let path = dir.join(candidate);
        match create_new(&path) {
            Ok(file) => {
                drop(file);
                return Ok(path);
            }
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "too many files with this name",
    ))
}

fn create_new(path: &Path) -> io::Result<fs::File> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o644);
    options.open(path)
}

fn write_file(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let mut file = create_new(path)?;
    file.write_all(bytes)?;
    file.sync_all()
}

/// Creates a new folder in `parent` named after `name` (cleaned like a file name, `fallback` when
/// nothing is left) and returns its path. A folder or file that exists is never reused: the new
/// one is called `name (1)`, `name (2)`, and so on. The parent must exist.
pub fn create_unique_dir(parent: &Path, name: &str, fallback: &str) -> io::Result<PathBuf> {
    let name = clean_name(name, fallback);
    for copy in 0..MAX_COPIES {
        let candidate = if copy == 0 {
            name.clone()
        } else {
            // Added at the end: a folder name has no extension ("Invoice 1.5" stays whole).
            format!("{name} ({copy})")
        };
        let path = parent.join(candidate);
        match fs::create_dir(&path) {
            Ok(()) => return Ok(path),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "too many folders with this name",
    ))
}

/// The folder the **Show folder** button may open for `path`: the folder itself, or the folder
/// of a file, and only if it is inside `downloads` (or is `downloads`). Both are resolved first,
/// so `..` and symbolic links cannot lead out. The result is absolute, so it can never be read
/// as an option by the program that opens it.
pub fn folder_to_show(downloads: &Path, path: &Path) -> Result<PathBuf, Error> {
    let refused = || Error::Other("Only folders inside Downloads can be shown.".into());
    if !path.is_absolute() {
        return Err(refused());
    }
    let downloads = downloads.canonicalize()?;
    let resolved = path
        .canonicalize()
        .map_err(|_| Error::Other("That folder no longer exists.".into()))?;
    let folder = if resolved.is_dir() {
        resolved
    } else {
        resolved.parent().ok_or_else(refused)?.to_path_buf()
    };
    // `starts_with` compares whole path components: `Downloads-old` is not inside `Downloads`.
    if folder.starts_with(&downloads) {
        Ok(folder)
    } else {
        Err(refused())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A temporary folder that is removed when the test ends.
    struct TestDir(PathBuf);

    impl TestDir {
        fn new() -> TestDir {
            static N: AtomicU32 = AtomicU32::new(0);
            let path = std::env::temp_dir().join(format!(
                "patra-test-{}-{}",
                std::process::id(),
                N.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir_all(&path).unwrap();
            TestDir(path.canonicalize().unwrap())
        }

        fn join(&self, name: &str) -> PathBuf {
            self.0.join(name)
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn names(dir: &TestDir) -> Vec<String> {
        let mut found: Vec<String> = fs::read_dir(&dir.0)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        found.sort();
        found
    }

    // ---- clean_file_name -----------------------------------------------------------------

    #[test]
    fn an_ordinary_name_is_kept() {
        assert_eq!(clean_file_name("Report 2026.pdf"), "Report 2026.pdf");
        assert_eq!(
            clean_file_name("résumé 日本語 (final).docx"),
            "résumé 日本語 (final).docx"
        );
    }

    #[test]
    fn path_parts_are_dropped_so_a_name_cannot_leave_the_folder() {
        assert_eq!(clean_file_name("../../etc/passwd"), "passwd");
        assert_eq!(clean_file_name("/etc/cron.d/job"), "job");
        assert_eq!(clean_file_name("..\\..\\Windows\\evil.exe"), "evil.exe");
        assert_eq!(clean_file_name("a/b\\c/d.txt"), "d.txt");
        assert_eq!(clean_file_name("dir/"), FALLBACK_NAME);
    }

    #[test]
    fn leading_dots_trailing_dots_and_spaces_are_removed() {
        assert_eq!(clean_file_name(".bashrc"), "bashrc");
        assert_eq!(clean_file_name("...hidden.txt"), "hidden.txt");
        assert_eq!(clean_file_name("report.pdf."), "report.pdf");
        assert_eq!(clean_file_name("  spaced name.txt  "), "spaced name.txt");
        for name in [".", "..", "...", " . ", "./.."] {
            assert_eq!(clean_file_name(name), FALLBACK_NAME, "{name:?}");
        }
    }

    #[test]
    fn control_and_direction_characters_are_removed() {
        assert_eq!(clean_file_name("a\u{0}b\nc\td.txt"), "abcd.txt");
        assert_eq!(clean_file_name("invoice\u{202e}fdp.exe"), "invoicefdp.exe");
        assert_eq!(
            clean_file_name("a\u{200b}b\u{feff}c\u{2066}d.txt"),
            "abcd.txt"
        );
        assert_eq!(clean_file_name("\u{7f}\u{1b}"), FALLBACK_NAME);
    }

    #[test]
    fn characters_other_systems_refuse_become_nothing() {
        assert_eq!(clean_file_name("a:b*c?d\"e<f>g|h.txt"), "abcdefgh.txt");
    }

    #[test]
    fn an_empty_name_gets_the_fallback() {
        assert_eq!(clean_file_name(""), FALLBACK_NAME);
        assert_eq!(clean_file_name("   "), FALLBACK_NAME);
    }

    #[test]
    fn a_long_name_is_cut_at_a_character_boundary_and_keeps_its_extension() {
        let long = format!("{}.pdf", "a".repeat(500));
        let cleaned = clean_file_name(&long);
        assert_eq!(cleaned.len(), MAX_NAME_BYTES);
        assert!(cleaned.ends_with("aaa.pdf"));

        // Three-byte characters: the cut must not split one.
        let wide = format!("{}.txt", "日".repeat(200));
        let cleaned = clean_file_name(&wide);
        assert!(cleaned.len() <= MAX_NAME_BYTES);
        assert!(cleaned.ends_with("日.txt"), "{cleaned}");
        assert!(cleaned.is_char_boundary(cleaned.len()));
    }

    #[test]
    fn a_long_extension_is_cut_with_the_name() {
        let weird = format!("name.{}", "x".repeat(300));
        let cleaned = clean_file_name(&weird);
        assert_eq!(cleaned.len(), MAX_NAME_BYTES);
        assert!(cleaned.starts_with("name.xxx"));
    }

    #[test]
    fn cleaning_twice_changes_nothing() {
        for name in ["../a b.pdf", "\u{202e}x", "日本語.txt", &"z".repeat(400)] {
            let once = clean_file_name(name);
            assert_eq!(clean_file_name(&once), once);
        }
    }

    // ---- save_new_file -------------------------------------------------------------------

    #[test]
    fn a_file_is_written_with_its_content() {
        let dir = TestDir::new();
        let path = save_new_file(&dir.0, "report.pdf", b"%PDF bytes \xff\x00").unwrap();
        assert_eq!(path, dir.join("report.pdf"));
        assert_eq!(fs::read(&path).unwrap(), b"%PDF bytes \xff\x00");
        assert_eq!(names(&dir), ["report.pdf"], "no temporary file is left");
    }

    #[test]
    fn the_name_is_cleaned_before_the_file_is_written() {
        let dir = TestDir::new();
        let path = save_new_file(&dir.0, "../../outside.txt", b"x").unwrap();
        assert_eq!(path, dir.join("outside.txt"));
        assert!(!dir.0.parent().unwrap().join("outside.txt").exists());
    }

    #[test]
    fn an_existing_file_is_never_overwritten() {
        let dir = TestDir::new();
        fs::write(dir.join("a.pdf"), b"mine").unwrap();

        let first = save_new_file(&dir.0, "a.pdf", b"one").unwrap();
        let second = save_new_file(&dir.0, "a.pdf", b"two").unwrap();

        assert_eq!(first, dir.join("a (1).pdf"));
        assert_eq!(second, dir.join("a (2).pdf"));
        assert_eq!(fs::read(dir.join("a.pdf")).unwrap(), b"mine", "untouched");
        assert_eq!(fs::read(&first).unwrap(), b"one");
        assert_eq!(fs::read(&second).unwrap(), b"two");
    }

    #[test]
    fn copies_of_a_name_without_an_extension_or_with_several_dots() {
        let dir = TestDir::new();
        assert_eq!(
            save_new_file(&dir.0, "README", b"1").unwrap(),
            dir.join("README")
        );
        assert_eq!(
            save_new_file(&dir.0, "README", b"2").unwrap(),
            dir.join("README (1)")
        );
        assert_eq!(
            save_new_file(&dir.0, "x.tar.gz", b"1").unwrap(),
            dir.join("x.tar.gz")
        );
        assert_eq!(
            save_new_file(&dir.0, "x.tar.gz", b"2").unwrap(),
            dir.join("x.tar (1).gz")
        );
    }

    #[test]
    fn a_name_that_is_a_folder_is_not_replaced() {
        let dir = TestDir::new();
        fs::create_dir(dir.join("docs")).unwrap();
        let path = save_new_file(&dir.0, "docs", b"file").unwrap();
        assert_eq!(path, dir.join("docs (1)"));
        assert!(dir.join("docs").is_dir());
    }

    #[test]
    fn it_gives_up_after_a_thousand_copies() {
        let dir = TestDir::new();
        fs::write(dir.join("a.txt"), b"x").unwrap();
        for n in 1..MAX_COPIES {
            fs::write(dir.join(&format!("a ({n}).txt")), b"x").unwrap();
        }
        let error = save_new_file(&dir.0, "a.txt", b"new").unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);
    }

    #[test]
    fn a_failed_save_leaves_nothing_behind() {
        let dir = TestDir::new();
        let missing = dir.join("no-such-folder");
        assert!(save_new_file(&missing, "a.txt", b"x").is_err());
        assert_eq!(names(&dir), Vec::<String>::new());
    }

    #[cfg(unix)]
    #[test]
    fn a_saved_file_is_never_executable() {
        use std::os::unix::fs::PermissionsExt;
        let dir = TestDir::new();
        let path = save_new_file(&dir.0, "run.sh", b"#!/bin/sh\n").unwrap();
        let mode = fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o111, 0, "{mode:o}");
    }

    #[test]
    fn two_saves_of_one_name_at_once_get_two_files() {
        let dir = TestDir::new();
        let path = dir.0.clone();
        let handles: Vec<_> = (0..8)
            .map(|i| {
                let path = path.clone();
                std::thread::spawn(move || save_new_file(&path, "same.txt", &[i]).unwrap())
            })
            .collect();
        let mut saved: Vec<PathBuf> = handles.into_iter().map(|h| h.join().unwrap()).collect();
        saved.sort();
        saved.dedup();
        assert_eq!(saved.len(), 8, "every save got its own name");
        assert_eq!(names(&dir).len(), 8, "and no temporary file is left");
    }

    // ---- create_unique_dir ---------------------------------------------------------------

    #[test]
    fn a_folder_is_named_after_the_cleaned_subject() {
        let dir = TestDir::new();
        let made = create_unique_dir(&dir.0, "Invoice: March 2026", "message").unwrap();
        assert_eq!(made, dir.join("Invoice March 2026"));
        assert!(made.is_dir());
    }

    #[test]
    fn a_folder_that_exists_is_not_reused() {
        let dir = TestDir::new();
        fs::write(dir.join("Report"), b"a file").unwrap();
        let first = create_unique_dir(&dir.0, "Report", "message").unwrap();
        let second = create_unique_dir(&dir.0, "Report", "message").unwrap();
        assert_eq!(first, dir.join("Report (1)"));
        assert_eq!(second, dir.join("Report (2)"));
        assert_eq!(fs::read(dir.join("Report")).unwrap(), b"a file");
    }

    #[test]
    fn a_dot_in_a_folder_name_is_not_an_extension() {
        let dir = TestDir::new();
        create_unique_dir(&dir.0, "Plan v1.5", "message").unwrap();
        let again = create_unique_dir(&dir.0, "Plan v1.5", "message").unwrap();
        assert_eq!(again, dir.join("Plan v1.5 (1)"));
    }

    #[test]
    fn an_empty_or_hostile_subject_gets_the_fallback_or_stays_inside() {
        let dir = TestDir::new();
        for subject in ["", "   ", "...", "../.."] {
            let made = create_unique_dir(&dir.0, subject, "message").unwrap();
            assert_eq!(made.parent().unwrap(), dir.0, "{subject:?}");
        }
        assert!(dir.join("message").is_dir());
        let outside = create_unique_dir(&dir.0, "../../escape", "message").unwrap();
        assert_eq!(outside, dir.join("escape"));
    }

    #[test]
    fn a_folder_cannot_be_made_in_a_missing_parent() {
        let dir = TestDir::new();
        assert!(create_unique_dir(&dir.join("nope"), "x", "message").is_err());
    }

    // ---- folder_to_show ------------------------------------------------------------------

    #[test]
    fn downloads_itself_a_folder_in_it_and_the_folder_of_a_file_are_accepted() {
        let downloads = TestDir::new();
        fs::create_dir_all(downloads.join("Invoice")).unwrap();
        fs::write(downloads.join("Invoice/a.pdf"), b"x").unwrap();
        fs::write(downloads.join("b.pdf"), b"x").unwrap();

        let shown = |p: PathBuf| folder_to_show(&downloads.0, &p).unwrap();
        assert_eq!(shown(downloads.0.clone()), downloads.0);
        assert_eq!(shown(downloads.join("Invoice")), downloads.join("Invoice"));
        assert_eq!(
            shown(downloads.join("Invoice/a.pdf")),
            downloads.join("Invoice")
        );
        assert_eq!(shown(downloads.join("b.pdf")), downloads.0);
    }

    #[test]
    fn a_folder_outside_downloads_is_refused() {
        let root = TestDir::new();
        fs::create_dir_all(root.join("Downloads")).unwrap();
        fs::create_dir_all(root.join("Downloads-old")).unwrap();
        fs::create_dir_all(root.join("Documents")).unwrap();
        let downloads = root.join("Downloads");

        for outside in [
            root.0.clone(),
            root.join("Documents"),
            root.join("Downloads-old"),
            PathBuf::from("/"),
            PathBuf::from("/etc"),
        ] {
            assert!(folder_to_show(&downloads, &outside).is_err(), "{outside:?}");
        }
    }

    #[test]
    fn dot_dot_cannot_lead_out_of_downloads() {
        let root = TestDir::new();
        fs::create_dir_all(root.join("Downloads/sub")).unwrap();
        fs::create_dir_all(root.join("Secret")).unwrap();
        let downloads = root.join("Downloads");

        let sneaky = downloads.join("sub/../../Secret");
        assert!(folder_to_show(&downloads, &sneaky).is_err());
        let inside = downloads.join("sub/../sub");
        assert_eq!(
            folder_to_show(&downloads, &inside).unwrap(),
            downloads.join("sub")
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_symbolic_link_cannot_lead_out_of_downloads() {
        let root = TestDir::new();
        fs::create_dir_all(root.join("Downloads")).unwrap();
        fs::create_dir_all(root.join("Secret")).unwrap();
        fs::write(root.join("Secret/key.txt"), b"x").unwrap();
        let downloads = root.join("Downloads");
        std::os::unix::fs::symlink(root.join("Secret"), downloads.join("link")).unwrap();
        std::os::unix::fs::symlink(root.join("Secret/key.txt"), downloads.join("file-link"))
            .unwrap();

        assert!(folder_to_show(&downloads, &downloads.join("link")).is_err());
        assert!(folder_to_show(&downloads, &downloads.join("file-link")).is_err());
    }

    #[test]
    fn a_relative_or_missing_path_is_refused() {
        let downloads = TestDir::new();
        assert!(folder_to_show(&downloads.0, Path::new("Invoice")).is_err());
        assert!(folder_to_show(&downloads.0, Path::new("-rf")).is_err());
        assert!(folder_to_show(&downloads.0, Path::new("")).is_err());
        let gone = folder_to_show(&downloads.0, &downloads.join("never-made")).unwrap_err();
        assert!(gone.to_string().contains("no longer exists"), "{gone}");
    }
}
