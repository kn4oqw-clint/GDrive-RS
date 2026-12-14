//! Transfer speed: per-job speed profiles that turn into rclone flags.
//!
//! rclone's defaults (4 transfers, 8 checkers, no fast list, 8 MiB Drive upload
//! chunks) are cautious. A first sync or a full re-sync moves many files at once, so
//! it gets more parallel transfers, fast listing and larger upload chunks, with the
//! smallest files first so most of the folder appears early. Routine runs stay
//! lighter. Pacing (--tpslimit, --drive-pacer-min-sleep) is left at rclone's
//! defaults so Google's API limits are respected.
//!
//! Every flag here was checked against rclone bisync and copy on rclone 1.60 (the
//! version in CI). Flags the user sets in "Additional rclone flags" always win: the
//! profile then leaves that flag out instead of passing it twice.
//!
//! Memory: rclone buffers one upload chunk per transfer, so Drive uploads can hold
//! chunk size x transfers in RAM. The chunk size is lowered until that product is at
//! most MEMORY_CAP_BYTES (1 GiB). --fast-list also trades memory for speed: the whole
//! remote listing is held in memory (roughly 1 KB per object) in exchange for far
//! fewer API calls.

use serde::{Deserialize, Serialize};

/// How hard a job pushes when it syncs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum SpeedProfile {
    /// Faster first sync, light routine runs.
    #[default]
    Balanced,
    /// The most parallel first sync; routine runs as Balanced.
    FastFirstSync,
    /// Close to rclone's defaults, for slow connections or shared machines.
    Gentle,
}

impl SpeedProfile {
    pub const ALL: [SpeedProfile; 3] = [
        SpeedProfile::Balanced,
        SpeedProfile::FastFirstSync,
        SpeedProfile::Gentle,
    ];

    pub fn label(self) -> &'static str {
        match self {
            SpeedProfile::Balanced => "Balanced",
            SpeedProfile::FastFirstSync => "Fast first sync",
            SpeedProfile::Gentle => "Gentle",
        }
    }

    pub fn description(self) -> &'static str {
        match self {
            SpeedProfile::Balanced => "Faster first sync, light routine syncs.",
            SpeedProfile::FastFirstSync => "16 files at once in the first sync. Uses more memory.",
            SpeedProfile::Gentle => {
                "Fewer files at a time. For slow connections or busy computers."
            }
        }
    }
}

/// Most parallel transfers a profile (or the memory cap) will use.
pub const MAX_TRANSFERS: u32 = 16;
/// Upper bound for buffered Drive upload chunks: chunk size x transfers.
pub const MEMORY_CAP_BYTES: u64 = 1 << 30;
/// rclone's own Drive chunk size; the cap never goes below it.
pub const MIN_CHUNK_MIB: u64 = 8;

/// The flags one run gets from its profile, before the user's own flags are applied.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PerfPlan {
    pub transfers: u32,
    pub checkers: u32,
    pub fast_list: bool,
    /// Drive upload chunk size in MiB; None keeps rclone's default.
    pub chunk_mib: Option<u64>,
    /// --order-by size,ascending: small files first.
    pub small_first: bool,
}

/// The plan for a profile. full: a first sync or full re-sync (--resync), including
/// its preview; otherwise a routine run.
pub fn plan(profile: SpeedProfile, full: bool) -> PerfPlan {
    let routine = PerfPlan {
        transfers: 4,
        checkers: 8,
        fast_list: true,
        chunk_mib: None,
        small_first: false,
    };
    match (profile, full) {
        (SpeedProfile::Gentle, _) => PerfPlan {
            transfers: 2,
            checkers: 4,
            fast_list: false,
            chunk_mib: None,
            small_first: false,
        },
        (SpeedProfile::Balanced, true) => PerfPlan {
            transfers: 8,
            checkers: 16,
            fast_list: true,
            chunk_mib: Some(64),
            small_first: true,
        },
        (SpeedProfile::FastFirstSync, true) => PerfPlan {
            transfers: MAX_TRANSFERS,
            checkers: 16,
            fast_list: true,
            chunk_mib: Some(64),
            small_first: true,
        },
        (_, false) => routine,
    }
}

/// The largest chunk size (MiB, a power of two as Drive requires) not above
/// chunk_mib that keeps chunk x transfers within MEMORY_CAP_BYTES. Never below
/// MIN_CHUNK_MIB.
pub fn capped_chunk_mib(chunk_mib: u64, transfers: u32) -> u64 {
    let transfers = u64::from(transfers.max(1));
    let mut chunk = chunk_mib.max(MIN_CHUNK_MIB);
    if !chunk.is_power_of_two() {
        chunk = chunk.next_power_of_two() / 2;
    }
    while chunk > MIN_CHUNK_MIB && chunk * (1 << 20) * transfers > MEMORY_CAP_BYTES {
        chunk /= 2;
    }
    chunk
}

/// Flag names (with leading dashes, without values) present in the user's words.
fn user_flag(words: &[String], name: &str) -> Option<Option<String>> {
    let mut found = None;
    let mut it = words.iter().peekable();
    while let Some(w) = it.next() {
        if let Some(v) = w.strip_prefix(name).and_then(|r| r.strip_prefix('=')) {
            found = Some(Some(v.to_string()));
        } else if w == name {
            let value = it
                .peek()
                .filter(|n| !n.starts_with('-'))
                .map(|n| n.to_string());
            found = Some(value);
        }
    }
    found
}

/// rclone flags for one run: the profile's plan with the memory cap applied, minus
/// anything the user set in their own flags (which are appended after these and so
/// always win). Also stops cleanly on Google's daily upload limit.
pub fn perf_args(profile: SpeedProfile, full: bool, user_words: &[String]) -> Vec<String> {
    let p = plan(profile, full);
    let user_transfers = user_flag(user_words, "--transfers")
        .flatten()
        .and_then(|v| v.parse::<u32>().ok());
    let mut out = Vec::new();
    let mut push = |name: &str, value: Option<String>| {
        if user_flag(user_words, name).is_none() {
            out.push(match value {
                Some(v) => format!("{name}={v}"),
                None => name.to_string(),
            });
        }
    };
    push(
        "--transfers",
        Some(p.transfers.min(MAX_TRANSFERS).to_string()),
    );
    push("--checkers", Some(p.checkers.to_string()));
    if p.fast_list {
        push("--fast-list", None);
    }
    if let Some(chunk) = p.chunk_mib {
        let transfers = user_transfers.unwrap_or(p.transfers);
        push(
            "--drive-chunk-size",
            Some(format!("{}M", capped_chunk_mib(chunk, transfers))),
        );
    }
    if p.small_first {
        push("--order-by", Some("size,ascending".into()));
    }
    // Make Google's daily upload limit stop the run at once instead of retrying for
    // a long time; the app then shows the job as paused until tomorrow.
    push("--drive-stop-on-upload-limit", None);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn words(s: &str) -> Vec<String> {
        s.split_whitespace().map(str::to_string).collect()
    }

    #[test]
    fn first_sync_and_routine_flag_sets() {
        assert_eq!(
            perf_args(SpeedProfile::Balanced, true, &[]),
            words("--transfers=8 --checkers=16 --fast-list --drive-chunk-size=64M --order-by=size,ascending --drive-stop-on-upload-limit")
        );
        assert_eq!(
            perf_args(SpeedProfile::Balanced, false, &[]),
            words("--transfers=4 --checkers=8 --fast-list --drive-stop-on-upload-limit")
        );
        assert_eq!(
            perf_args(SpeedProfile::FastFirstSync, true, &[]),
            words("--transfers=16 --checkers=16 --fast-list --drive-chunk-size=64M --order-by=size,ascending --drive-stop-on-upload-limit")
        );
        assert_eq!(
            perf_args(SpeedProfile::FastFirstSync, false, &[]),
            perf_args(SpeedProfile::Balanced, false, &[])
        );
        assert_eq!(
            perf_args(SpeedProfile::Gentle, true, &[]),
            words("--transfers=2 --checkers=4 --drive-stop-on-upload-limit")
        );
    }

    #[test]
    fn user_flags_win_over_the_profile() {
        let user = words("--transfers 12 --checkers=4 --order-by=name --fast-list");
        let a = perf_args(SpeedProfile::Balanced, true, &user);
        assert_eq!(
            a,
            words("--drive-chunk-size=64M --drive-stop-on-upload-limit"),
            "only flags the user did not set remain"
        );
        // The user's transfer count drives the memory cap for the profile's chunk.
        let a = perf_args(SpeedProfile::Balanced, true, &words("--transfers=32"));
        assert!(a.contains(&"--drive-chunk-size=32M".to_string()));
        let a = perf_args(
            SpeedProfile::Balanced,
            true,
            &words("--drive-chunk-size=256M"),
        );
        assert!(!a.iter().any(|w| w.starts_with("--drive-chunk-size")));
        assert!(user_flag(&words("--fast-listing"), "--fast-list").is_none());
    }

    #[test]
    fn memory_cap_keeps_chunks_times_transfers_within_one_gib() {
        assert_eq!(capped_chunk_mib(64, 8), 64);
        assert_eq!(capped_chunk_mib(64, 16), 64);
        assert_eq!(capped_chunk_mib(64, 32), 32);
        assert_eq!(capped_chunk_mib(256, 16), 64);
        assert_eq!(
            capped_chunk_mib(100, 1),
            64,
            "rounded down to a power of two"
        );
        assert_eq!(
            capped_chunk_mib(64, 1000),
            MIN_CHUNK_MIB,
            "never below rclone's default"
        );
        for p in SpeedProfile::ALL {
            for full in [true, false] {
                let plan = plan(p, full);
                let chunk = plan
                    .chunk_mib
                    .map(|c| capped_chunk_mib(c, plan.transfers))
                    .unwrap_or(MIN_CHUNK_MIB);
                assert!(chunk * (1 << 20) * u64::from(plan.transfers) <= MEMORY_CAP_BYTES);
                assert!(plan.transfers <= MAX_TRANSFERS);
            }
        }
    }
}
