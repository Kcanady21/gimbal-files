// SPDX-License-Identifier: GPL-3.0-or-later
//! Entry names as an archive stores them, and what Gimbal makes of them.
//!
//! An entry name is untrusted text. [`place`] sorts each one into a path
//! Gimbal is willing to write, or marks it unsafe.

use std::ffi::{OsStr, OsString};
use std::os::unix::ffi::{OsStrExt, OsStringExt};

/// Where an entry's stored name puts it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Placement {
    /// A relative path of ordinary components, joined with `/`.
    Safe(OsString),
    /// The name is absolute, climbs out with `..`, is empty, starts with a
    /// drive letter or holds a NUL byte. The entry is listed under its raw
    /// name, as a child of the archive's root, and is never extracted.
    Unsafe(OsString),
}

/// How a format separates the components of an entry name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum NameRules {
    /// `/` only. In a tar file a backslash is an ordinary character.
    SlashOnly,
    /// `/` or `\`, and a leading `C:` is a drive letter. Tools on Windows
    /// write zip and 7z names this way.
    WindowsLike,
}

/// Sorts a stored name into a path Gimbal will write, or marks it unsafe.
pub(crate) fn place(raw: &[u8], rules: NameRules) -> Placement {
    let stored = || OsString::from_vec(raw.to_vec());
    let is_separator =
        |byte: &u8| *byte == b'/' || (rules == NameRules::WindowsLike && *byte == b'\\');

    if raw.contains(&0) || raw.first().is_some_and(is_separator) || has_drive_letter(raw, rules) {
        return Placement::Unsafe(stored());
    }

    let mut parts: Vec<&[u8]> = Vec::new();
    for part in raw.split(is_separator) {
        match part {
            b"" | b"." => {}
            b".." => return Placement::Unsafe(stored()),
            part => parts.push(part),
        }
    }
    if parts.is_empty() {
        return Placement::Unsafe(stored());
    }
    Placement::Safe(OsString::from_vec(parts.join(&b'/')))
}

/// Whether a stored folder name only names the archive's own root: `.`,
/// `./` or `././`, as `tar -C dir .` writes. Such an entry is the root that
/// the index always has, not an entry of its own, so it is neither listed nor
/// reported as unsafe. A leading `/` is absolute and never counts.
pub(crate) fn names_the_root(raw: &[u8]) -> bool {
    !raw.is_empty()
        && raw[0] != b'/'
        && raw
            .split(|byte| *byte == b'/')
            .all(|part| part.is_empty() || part == b".")
}

fn has_drive_letter(raw: &[u8], rules: NameRules) -> bool {
    rules == NameRules::WindowsLike
        && raw.len() >= 2
        && raw[0].is_ascii_alphabetic()
        && raw[1] == b':'
}

/// The name to show for an entry with the inner path `path`: its last
/// component, or for an unsafe entry the whole stored name, so that
/// `../evil` is not presented as a file called `evil`.
pub(crate) fn display_name(path: &OsStr, unsafe_path: bool) -> &OsStr {
    if unsafe_path {
        return path;
    }
    path.as_bytes()
        .rsplit(|&byte| byte == b'/')
        .next()
        .map(OsStr::from_bytes)
        .unwrap_or(path)
}

/// The folder that holds `path`: everything before its last `/`. `None` for
/// a name with no `/`, which the archive's root holds.
pub(crate) fn parent(path: &OsStr) -> Option<&OsStr> {
    let bytes = path.as_bytes();
    let slash = bytes.iter().rposition(|&byte| byte == b'/')?;
    Some(OsStr::from_bytes(&bytes[..slash]))
}

/// Every folder between the archive's root and `path`, nearest first:
/// `a/b/c.txt` gives `a/b` and `a`.
pub(crate) fn ancestors(path: &OsStr) -> impl Iterator<Item = &OsStr> {
    let mut rest = path;
    std::iter::from_fn(move || {
        let slash = rest.as_bytes().iter().rposition(|&byte| byte == b'/')?;
        rest = OsStr::from_bytes(&rest.as_bytes()[..slash]);
        Some(rest)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_dot_names_name_the_root() {
        for raw in [&b"."[..], b"./", b"././", b".//"] {
            assert!(names_the_root(raw), "{raw:?}");
        }
        for raw in [&b""[..], b"/", b"/.", b"..", b"./..", b"a", b"./a"] {
            assert!(!names_the_root(raw), "{raw:?}");
        }
    }

    fn safe(raw: &[u8], rules: NameRules) -> OsString {
        match place(raw, rules) {
            Placement::Safe(path) => path,
            Placement::Unsafe(path) => panic!("{path:?} should be safe"),
        }
    }

    fn is_unsafe(raw: &[u8], rules: NameRules) -> bool {
        matches!(place(raw, rules), Placement::Unsafe(path) if path.as_bytes() == raw)
    }

    #[test]
    fn ordinary_names_keep_their_components() {
        assert_eq!(safe(b"a.txt", NameRules::SlashOnly), "a.txt");
        assert_eq!(safe(b"a/b/c.txt", NameRules::SlashOnly), "a/b/c.txt");
        assert_eq!(
            safe(b"with space/\xC3\xA9.txt", NameRules::SlashOnly),
            "with space/\u{e9}.txt"
        );
        assert_eq!(
            safe(b"line\nbreak.txt", NameRules::SlashOnly),
            "line\nbreak.txt"
        );
        assert_eq!(
            safe(b"\xff\xfe.raw", NameRules::SlashOnly),
            OsStr::from_bytes(b"\xff\xfe.raw")
        );
    }

    #[test]
    fn empty_and_current_directory_parts_are_dropped() {
        assert_eq!(safe(b"a/./b//c.txt", NameRules::SlashOnly), "a/b/c.txt");
        assert_eq!(safe(b"folder/", NameRules::SlashOnly), "folder");
        assert_eq!(safe(b"a\\b.txt", NameRules::SlashOnly), "a\\b.txt");
    }

    #[test]
    fn windows_names_use_both_separators() {
        assert_eq!(safe(b"a\\b\\c.txt", NameRules::WindowsLike), "a/b/c.txt");
        assert_eq!(safe(b"a\\b/c.txt", NameRules::WindowsLike), "a/b/c.txt");
    }

    #[test]
    fn escaping_and_empty_names_are_unsafe_under_their_raw_name() {
        for raw in [
            &b"../evil"[..],
            b"/etc/passwd",
            b"a/../../evil",
            b"ok/..",
            b"..",
            b"",
            b".",
            b"./",
            b"bad\0name",
        ] {
            assert!(is_unsafe(raw, NameRules::SlashOnly), "{raw:?}");
            assert!(is_unsafe(raw, NameRules::WindowsLike), "{raw:?}");
        }
    }

    #[test]
    fn drive_letters_are_unsafe_only_for_zip_and_7z_names() {
        assert!(is_unsafe(b"C:\\Windows\\win.ini", NameRules::WindowsLike));
        assert!(is_unsafe(b"c:notes.txt", NameRules::WindowsLike));
        assert!(is_unsafe(b"a:c/b.txt", NameRules::WindowsLike));
        assert_eq!(
            safe(b"C:\\Windows\\win.ini", NameRules::SlashOnly),
            "C:\\Windows\\win.ini"
        );
        assert_eq!(safe(b"a/c:d.txt", NameRules::WindowsLike), "a/c:d.txt");
    }

    #[test]
    fn display_names_and_ancestors() {
        assert_eq!(display_name(OsStr::new("a/b/c.txt"), false), "c.txt");
        assert_eq!(display_name(OsStr::new("../evil"), true), "../evil");
        assert_eq!(display_name(OsStr::new("/etc/passwd"), true), "/etc/passwd");

        let path = OsStr::new("a/b/c.txt");
        let ancestors: Vec<&OsStr> = ancestors(path).collect();
        assert_eq!(ancestors, [OsStr::new("a/b"), OsStr::new("a")]);
        assert_eq!(parent(OsStr::new("a.txt")), None);
        assert_eq!(parent(path), Some(OsStr::new("a/b")));
    }
}
