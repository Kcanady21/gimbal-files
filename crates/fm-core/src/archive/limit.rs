// SPDX-License-Identifier: GPL-3.0-or-later
//! The byte and entry budgets that stop a hostile archive.

use super::{ArchiveError, ArchiveLimits, Entry, quoted};

/// What one read, extraction or copy may still unpack.
#[derive(Debug)]
pub(crate) struct Budget {
    ceiling: u64,
    charged: u64,
    max_entry_ratio: u64,
    /// Below this many unpacked bytes the ratio limits don't apply.
    ratio_floor: u64,
    /// Whether the ceiling is set by the ratio against the archive's size,
    /// rather than by [`ArchiveLimits::max_total_bytes`].
    ratio_limited: bool,
    max_total_ratio: u64,
    max_total_bytes: u64,
}

impl Budget {
    pub(crate) fn new(limits: &ArchiveLimits, archive_bytes: u64) -> Self {
        let by_ratio = archive_bytes
            .saturating_mul(limits.max_total_ratio)
            .max(limits.ratio_floor);
        let ratio_limited = archive_bytes > 0 && by_ratio < limits.max_total_bytes;
        let ceiling = if ratio_limited {
            by_ratio
        } else {
            limits.max_total_bytes
        };
        Budget {
            ceiling,
            charged: 0,
            max_entry_ratio: limits.max_entry_ratio,
            ratio_floor: limits.ratio_floor,
            ratio_limited,
            max_total_ratio: limits.max_total_ratio,
            max_total_bytes: limits.max_total_bytes,
        }
    }

    /// Checks one entry's declared size against its packed size and the whole
    /// budget. Nothing is charged: [`Budget::charge`] does that as bytes
    /// actually arrive.
    pub(crate) fn check_entry(&self, entry: &Entry) -> Result<(), ArchiveError> {
        if let Some(packed) = entry.packed_size.filter(|&packed| packed > 0)
            && entry.size > self.ratio_floor
            && entry.size > packed.saturating_mul(self.max_entry_ratio)
        {
            return Err(ArchiveError::Limit {
                reason: format!(
                    "{} unpacks to more than {} times its size inside the archive",
                    quoted(&entry.path),
                    self.max_entry_ratio
                ),
            });
        }
        if entry.size > self.ceiling.saturating_sub(self.charged) {
            return Err(self.over());
        }
        Ok(())
    }

    /// Refuses a declared size that would pass the ceiling.
    pub(crate) fn admit(&self, bytes: u64) -> Result<(), ArchiveError> {
        if bytes > self.ceiling.saturating_sub(self.charged) {
            return Err(self.over());
        }
        Ok(())
    }

    /// Counts bytes as they unpack.
    pub(crate) fn charge(&mut self, bytes: u64) -> Result<(), ArchiveError> {
        self.charged = self.charged.saturating_add(bytes);
        if self.charged > self.ceiling {
            return Err(self.over());
        }
        Ok(())
    }

    fn over(&self) -> ArchiveError {
        ArchiveError::Limit {
            reason: if self.ratio_limited {
                format!(
                    "this archive's contents expand more than {} times its own size",
                    self.max_total_ratio
                )
            } else {
                format!(
                    "this archive would unpack more than {}",
                    human_bytes(self.max_total_bytes)
                )
            },
        }
    }
}

/// Refuses an archive whose index is already over the entry limit.
pub(crate) fn check_count(limits: &ArchiveLimits, count: usize) -> Result<(), ArchiveError> {
    if count > limits.max_entries {
        return Err(ArchiveError::Limit {
            reason: format!("this archive has more than {} entries", limits.max_entries),
        });
    }
    Ok(())
}

fn human_bytes(bytes: u64) -> String {
    const UNITS: [(&str, u64); 4] = [
        ("GiB", 1 << 30),
        ("MiB", 1 << 20),
        ("KiB", 1 << 10),
        ("bytes", 1),
    ];
    for (name, size) in UNITS {
        if bytes >= size {
            if size == 1 {
                return format!("{bytes} bytes");
            }
            return format!("{} {name}", bytes / size);
        }
    }
    "0 bytes".to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::archive::EntryKind;
    use std::ffi::OsString;

    fn entry(size: u64, packed: Option<u64>) -> Entry {
        Entry {
            path: OsString::from("big.bin"),
            kind: EntryKind::File,
            link_target: None,
            size,
            packed_size: packed,
            modified: None,
            unix_mode: None,
            encrypted: false,
            unsafe_path: false,
            synthesised: false,
            unsupported: None,
            ordinal: 0,
        }
    }

    #[test]
    fn a_ratio_over_the_limit_is_refused() {
        let limits = ArchiveLimits {
            ratio_floor: 0,
            ..ArchiveLimits::default()
        };
        let budget = Budget::new(&limits, 1 << 20);
        assert!(budget.check_entry(&entry(1000, Some(10))).is_ok());
        let error = budget.check_entry(&entry(1001, Some(10))).unwrap_err();
        assert!(matches!(error, ArchiveError::Limit { .. }));
    }

    #[test]
    fn small_entries_and_archives_pass_the_ratio_limits_below_the_floor() {
        // P2bf live run: a 3,000-byte text file packed to a few dozen bytes
        // was refused as a bomb. Below the floor neither ratio applies.
        let limits = ArchiveLimits::default();
        let mut budget = Budget::new(&limits, 1271);
        assert!(budget.check_entry(&entry(3000, Some(20))).is_ok());
        assert!(budget.charge(3027).is_ok());
        // Past the floor the entry ratio is enforced again.
        let big = limits.ratio_floor + 1;
        let error = budget
            .check_entry(&entry(big, Some(big / 1000)))
            .unwrap_err();
        assert!(matches!(error, ArchiveError::Limit { .. }));
        // And a tiny archive may unpack to the floor, not past it.
        let mut budget = Budget::new(&limits, 1271);
        assert!(budget.charge(limits.ratio_floor).is_ok());
        assert!(budget.charge(1).is_err());
    }

    #[test]
    fn the_total_ceiling_is_the_smaller_of_the_two() {
        let limits = ArchiveLimits {
            max_total_bytes: 1 << 40,
            max_total_ratio: 2,
            ratio_floor: 0,
            ..ArchiveLimits::default()
        };
        let mut budget = Budget::new(&limits, 100);
        assert!(budget.charge(200).is_ok());
        assert!(budget.charge(1).is_err());
    }

    #[test]
    fn count_and_human_sizes() {
        let limits = ArchiveLimits {
            max_entries: 2,
            ..ArchiveLimits::default()
        };
        assert!(check_count(&limits, 2).is_ok());
        assert!(check_count(&limits, 3).is_err());
        assert_eq!(human_bytes(64 << 30), "64 GiB");
        assert_eq!(human_bytes(1000), "1000 bytes");
    }
}
