// SPDX-License-Identifier: GPL-3.0-or-later
//! Saying what kind of archive a file is, from its first bytes and its name.

use std::os::unix::ffi::OsStrExt;
use std::path::Path;

use super::ArchiveKind;

/// The size of one tar header block, the least a name-only check needs.
const TAR_BLOCK: usize = 512;

impl ArchiveKind {
    /// What kind of archive `path` is, given the first bytes of its content.
    ///
    /// The bytes decide: `first_bytes` should hold at least the first 512
    /// bytes (or the whole file when it is shorter). The name only refines a
    /// match, because gzip, bzip2, xz and zstd bytes could hold anything:
    /// `a.tgz` is a [`TarGz`](ArchiveKind::TarGz), `photo.jpg.gz` is not an
    /// archive Gimbal browses. A `.zip` that doesn't start with zip bytes is
    /// `None`, never a guess.
    pub fn detect(path: &Path, first_bytes: &[u8]) -> Option<ArchiveKind> {
        let name = path.file_name().unwrap_or_default();
        let name = name.as_bytes();

        if first_bytes.starts_with(b"7z\xBC\xAF\x27\x1C") {
            return Some(ArchiveKind::SevenZ);
        }
        if first_bytes.starts_with(b"PK\x03\x04")
            || first_bytes.starts_with(b"PK\x05\x06")
            || first_bytes.starts_with(b"PK\x07\x08")
        {
            return Some(ArchiveKind::Zip);
        }
        if first_bytes.starts_with(b"\x1F\x8B") {
            return ends_with_any(name, &[".tar.gz", ".tgz"]).then_some(ArchiveKind::TarGz);
        }
        if first_bytes.starts_with(b"BZh") && first_bytes.get(3).is_some_and(u8::is_ascii_digit) {
            return ends_with_any(name, &[".tar.bz2", ".tbz2", ".tbz"])
                .then_some(ArchiveKind::TarBz2);
        }
        if first_bytes.starts_with(b"\xFD7zXZ\x00") {
            return ends_with_any(name, &[".tar.xz", ".txz"]).then_some(ArchiveKind::TarXz);
        }
        if first_bytes.starts_with(b"\x28\xB5\x2F\xFD") {
            return ends_with_any(name, &[".tar.zst", ".tzst"]).then_some(ArchiveKind::TarZst);
        }
        (first_bytes.len() >= TAR_BLOCK && looks_like_tar(first_bytes)).then_some(ArchiveKind::Tar)
    }

    /// The file extension for a new archive of this kind, without the dot.
    pub fn extension(self) -> &'static str {
        match self {
            ArchiveKind::Zip => "zip",
            ArchiveKind::Tar => "tar",
            ArchiveKind::TarGz => "tar.gz",
            ArchiveKind::TarBz2 => "tar.bz2",
            ArchiveKind::TarXz => "tar.xz",
            ArchiveKind::TarZst => "tar.zst",
            ArchiveKind::SevenZ => "7z",
        }
    }

    /// A short name for menus and messages, such as "ZIP" or "TAR.XZ".
    pub fn label(self) -> &'static str {
        match self {
            ArchiveKind::Zip => "ZIP",
            ArchiveKind::Tar => "TAR",
            ArchiveKind::TarGz => "TAR.GZ",
            ArchiveKind::TarBz2 => "TAR.BZ2",
            ArchiveKind::TarXz => "TAR.XZ",
            ArchiveKind::TarZst => "TAR.ZST",
            ArchiveKind::SevenZ => "7Z",
        }
    }

    /// Whether [`create`](super::create) can write this kind.
    pub fn can_create(self) -> bool {
        matches!(
            self,
            ArchiveKind::Zip | ArchiveKind::SevenZ | ArchiveKind::TarGz | ArchiveKind::TarXz
        )
    }
}

/// A tar file has no signature at its start. Its first block is a header
/// whose checksum matches, and every format since 1988 (ustar, POSIX, GNU,
/// pax) also carries `ustar` at byte 257.
fn looks_like_tar(block: &[u8]) -> bool {
    if block.get(257..262) == Some(b"ustar") {
        return true;
    }
    tar_checksum(block)
        .is_some_and(|stored| stored == tar_sum(block, 0) || stored == tar_sum(block, 256))
}

/// The checksum a header block claims, from its octal field at bytes 148-156.
fn tar_checksum(block: &[u8]) -> Option<u64> {
    let field = block.get(148..156)?;
    let text: Vec<u8> = field
        .iter()
        .copied()
        .take_while(|&byte| byte != 0)
        .filter(|&byte| byte != b' ')
        .collect();
    if text.is_empty() || !text.iter().all(u8::is_ascii_digit) {
        return None;
    }
    std::str::from_utf8(&text)
        .ok()
        .and_then(|text| u64::from_str_radix(text, 8).ok())
}

/// The sum of a header block, counted with its checksum field as spaces.
/// `high` is subtracted from every byte above 127: very old tar files summed
/// their bytes as signed characters.
fn tar_sum(block: &[u8], high: i64) -> u64 {
    block
        .iter()
        .enumerate()
        .map(|(index, &byte)| {
            if (148..156).contains(&index) {
                i64::from(b' ')
            } else {
                i64::from(byte) - if byte >= 128 { high } else { 0 }
            }
        })
        .sum::<i64>() as u64
}

fn ends_with_ci(text: &[u8], suffix: &str) -> bool {
    text.len() >= suffix.len()
        && text[text.len() - suffix.len()..]
            .iter()
            .zip(suffix.as_bytes())
            .all(|(byte, lower)| byte.to_ascii_lowercase() == *lower)
}

fn ends_with_any(name: &[u8], suffixes: &[&str]) -> bool {
    suffixes.iter().any(|suffix| ends_with_ci(name, suffix))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A tar header block for `name` with its checksum field left as spaces,
    /// as `tar` wrote it before ustar.
    fn header_block(name: &str) -> Vec<u8> {
        let mut block = vec![0u8; TAR_BLOCK];
        block[..name.len()].copy_from_slice(name.as_bytes());
        block[100..107].copy_from_slice(b"0000644");
        block[108..115].copy_from_slice(b"0000000");
        block[116..123].copy_from_slice(b"0000000");
        block[124..135].copy_from_slice(b"00000000000");
        block[136..147].copy_from_slice(b"00000000000");
        block[148..156].copy_from_slice(b"        ");
        block
    }

    /// The same sum as [`tar_sum`], counted here a second time on purpose.
    fn checksum(block: &[u8], signed: bool) -> u64 {
        block
            .iter()
            .enumerate()
            .map(|(index, &byte)| {
                if (148..156).contains(&index) {
                    return i64::from(b' ');
                }
                i64::from(byte) - if signed && byte >= 128 { 256 } else { 0 }
            })
            .sum::<i64>() as u64
    }

    fn store_checksum(block: &mut [u8], sum: u64) {
        block[148..156].copy_from_slice(format!("{sum:06o}\0 ").as_bytes());
    }

    /// A valid pre-ustar header block for `name`.
    fn v7_header(name: &str) -> Vec<u8> {
        let mut block = header_block(name);
        let sum = checksum(&block, false);
        store_checksum(&mut block, sum);
        block
    }

    #[test]
    fn signatures_win_over_misleading_names() {
        assert_eq!(
            ArchiveKind::detect(Path::new("photos.tar"), b"PK\x03\x04rest"),
            Some(ArchiveKind::Zip)
        );
        assert_eq!(
            ArchiveKind::detect(Path::new("backup.zip"), b"7z\xBC\xAF\x27\x1C"),
            Some(ArchiveKind::SevenZ)
        );
        let tar = v7_header("a.txt");
        assert_eq!(
            ArchiveKind::detect(Path::new("not-a.zip"), &tar),
            Some(ArchiveKind::Tar)
        );
    }

    #[test]
    fn a_zip_name_alone_proves_nothing() {
        assert_eq!(ArchiveKind::detect(Path::new("a.zip"), b""), None);
        assert_eq!(
            ArchiveKind::detect(Path::new("a.zip"), b"hello, this is text"),
            None
        );
        assert_eq!(
            ArchiveKind::detect(Path::new("a.zip"), &v7_header("a.txt")),
            Some(ArchiveKind::Tar)
        );
        assert_eq!(
            ArchiveKind::detect(Path::new("a.epub"), b"PK\x05\x06"),
            Some(ArchiveKind::Zip)
        );
    }

    #[test]
    fn compressed_bytes_need_a_tar_name() {
        for (suffix, bytes, kind) in [
            (".tar.gz", &b"\x1F\x8B\x08\x00"[..], ArchiveKind::TarGz),
            (".TGZ", b"\x1F\x8B\x08\x00", ArchiveKind::TarGz),
            (".tar.bz2", b"BZh91AY&SY", ArchiveKind::TarBz2),
            (".tbz2", b"BZh91AY&SY", ArchiveKind::TarBz2),
            (".tbz", b"BZh91AY&SY", ArchiveKind::TarBz2),
            (".tar.xz", b"\xFD7zXZ\x00", ArchiveKind::TarXz),
            (".TXZ", b"\xFD7zXZ\x00", ArchiveKind::TarXz),
            (".tar.zst", b"\x28\xB5\x2F\xFD", ArchiveKind::TarZst),
            (".tzst", b"\x28\xB5\x2F\xFD", ArchiveKind::TarZst),
        ] {
            assert_eq!(
                ArchiveKind::detect(Path::new(&format!("x{suffix}")), bytes),
                Some(kind)
            );
            assert_eq!(ArchiveKind::detect(Path::new("x.zip"), bytes), None);
        }
        assert_eq!(
            ArchiveKind::detect(Path::new("photo.jpg.gz"), b"\x1F\x8B"),
            None
        );
        assert_eq!(
            ArchiveKind::detect(Path::new("data.xz"), b"\xFD7zXZ\x00"),
            None
        );
        assert_eq!(
            ArchiveKind::detect(Path::new("data.zst"), b"\x28\xB5\x2F\xFD"),
            None
        );
    }

    #[test]
    fn a_tar_needs_a_verifiable_first_block() {
        let block = v7_header("folder/");
        assert_eq!(
            ArchiveKind::detect(Path::new("a.tar"), &block),
            Some(ArchiveKind::Tar)
        );
        assert_eq!(
            ArchiveKind::detect(Path::new("no-extension"), &block),
            Some(ArchiveKind::Tar)
        );

        // The magic alone is enough, whichever way the checksum was counted.
        let mut ustar = v7_header("a.txt");
        ustar[257..263].copy_from_slice(b"ustar\0");
        assert_eq!(
            ArchiveKind::detect(Path::new("a.tar"), &ustar),
            Some(ArchiveKind::Tar)
        );

        // A name with a high byte and the signed sum, as the tar files of 1980 have.
        let mut signed = header_block("\u{FF}.txt");
        let signed_sum = checksum(&signed, true);
        store_checksum(&mut signed, signed_sum);
        assert_eq!(
            ArchiveKind::detect(Path::new("a.tar"), &signed),
            Some(ArchiveKind::Tar)
        );
        assert_ne!(checksum(&signed, false), checksum(&signed, true));

        let mut broken = block.clone();
        broken[0] = b'z';
        assert_eq!(ArchiveKind::detect(Path::new("a.tar"), &broken), None);
        assert_eq!(
            ArchiveKind::detect(Path::new("a.tar"), &vec![0u8; TAR_BLOCK]),
            None
        );
        assert_eq!(ArchiveKind::detect(Path::new("a.tar"), &block[..100]), None);
    }

    #[test]
    fn extensions_labels_and_creation() {
        assert_eq!(ArchiveKind::TarGz.extension(), "tar.gz");
        assert_eq!(ArchiveKind::SevenZ.label(), "7Z");
        assert!(ArchiveKind::Zip.can_create());
        assert!(ArchiveKind::SevenZ.can_create());
        assert!(ArchiveKind::TarGz.can_create());
        assert!(ArchiveKind::TarXz.can_create());
        assert!(!ArchiveKind::Tar.can_create());
        assert!(!ArchiveKind::TarBz2.can_create());
        assert!(!ArchiveKind::TarZst.can_create());
    }
}
