//! Windows executable candidate resolution (`PATHEXT` extensions and PE header sniffing).

use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};

const WINDOWS_EXECUTABLE_EXTENSIONS: &[&str] = &[".exe", ".cmd", ".bat", ".com"];

pub(crate) fn resolve_candidate_path(candidate: &Path) -> Option<PathBuf> {
    if has_windows_executable_extension(candidate) {
        return is_regular_file(candidate).then(|| candidate.to_path_buf());
    }

    for ext in WINDOWS_EXECUTABLE_EXTENSIONS {
        let with_ext = append_extension(candidate, ext);

        if is_regular_file(&with_ext) {
            return Some(with_ext);
        }
    }

    if is_windows_pe_file(candidate) {
        return Some(candidate.to_path_buf());
    }

    None
}

fn has_windows_executable_extension(path: &Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| {
            ext.eq_ignore_ascii_case("exe")
                || ext.eq_ignore_ascii_case("cmd")
                || ext.eq_ignore_ascii_case("bat")
                || ext.eq_ignore_ascii_case("com")
        })
}

fn append_extension(path: &Path, ext: &str) -> PathBuf {
    let mut os = path.as_os_str().to_os_string();

    os.push(ext);

    PathBuf::from(os)
}

fn is_regular_file(path: &Path) -> bool {
    fs::metadata(path).is_ok_and(|meta| meta.is_file())
}

fn is_windows_pe_file(path: &Path) -> bool {
    if !is_regular_file(path) {
        return false;
    }

    let Ok(mut file) = fs::File::open(path) else {
        return false;
    };

    let mut magic = [0u8; 2];

    file.read_exact(&mut magic).is_ok() && &magic == b"MZ"
}
