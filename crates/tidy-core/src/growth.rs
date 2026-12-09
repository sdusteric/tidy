//! Disk growth tracker across check ups (`data/growth.jsonl`).
//!
//! Each completed Cleanup scan during a check up appends one [`DiskSnapshot`] with per-group
//! allocated byte totals. [`latest_growth`] compares the last two snapshots so the owner can see
//! which groups grew or shrank since the previous check up.

use std::collections::BTreeMap;
use std::io;

use serde::{Deserialize, Serialize};

use crate::model::{Group, Plan};
use crate::paths::AppPaths;
use crate::store::{append_json_line, read_json_lines};

/// Per-group reclaimable totals recorded during one check up.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiskSnapshot {
    pub at: u64,
    pub safe_bytes: u64,
    pub review_bytes: u64,
    #[serde(default)]
    pub groups: BTreeMap<Group, u64>,
}

impl DiskSnapshot {
    pub fn from_plan(at: u64, plan: &Plan) -> DiskSnapshot {
        let mut groups = BTreeMap::new();
        for item in &plan.items {
            if item.bytes_alloc == 0 {
                continue;
            }
            let entry = groups.entry(item.group).or_insert(0u64);
            *entry = entry.saturating_add(item.bytes_alloc);
        }
        DiskSnapshot {
            at,
            safe_bytes: plan.safe_bytes(),
            review_bytes: plan.review_bytes(),
            groups,
        }
    }

    pub fn total_bytes(&self) -> u64 {
        self.groups
            .values()
            .copied()
            .fold(0u64, u64::saturating_add)
    }
}

/// Change in allocated bytes for one Cleanup group between two snapshots.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GroupGrowth {
    pub group: Group,
    pub previous_bytes: u64,
    pub current_bytes: u64,
    pub delta_bytes: i64,
}

/// Comparison between a previous snapshot and a newer snapshot.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiskGrowth {
    pub previous_at: u64,
    pub current_at: u64,
    pub total_delta_bytes: i64,
    pub safe_delta_bytes: i64,
    pub grew: Vec<GroupGrowth>,
    pub shrank: Vec<GroupGrowth>,
}

fn signed_diff(current: u64, previous: u64) -> i64 {
    if current >= previous {
        i64::try_from(current - previous).unwrap_or(i64::MAX)
    } else {
        -i64::try_from(previous - current).unwrap_or(i64::MAX)
    }
}

/// Compares `previous` against `current` and partitions changed groups into growing (largest
/// growth first) and shrinking (largest reduction first).
pub fn diff(previous: &DiskSnapshot, current: &DiskSnapshot) -> DiskGrowth {
    let mut grew = Vec::new();
    let mut shrank = Vec::new();

    for group in Group::ALL {
        let prev_bytes = previous.groups.get(&group).copied().unwrap_or(0);
        let curr_bytes = current.groups.get(&group).copied().unwrap_or(0);
        let delta = signed_diff(curr_bytes, prev_bytes);
        let entry = GroupGrowth {
            group,
            previous_bytes: prev_bytes,
            current_bytes: curr_bytes,
            delta_bytes: delta,
        };
        if delta > 0 {
            grew.push(entry);
        } else if delta < 0 {
            shrank.push(entry);
        }
    }

    grew.sort_by(|a, b| {
        b.delta_bytes
            .cmp(&a.delta_bytes)
            .then_with(|| a.group.cmp(&b.group))
    });
    shrank.sort_by(|a, b| {
        a.delta_bytes
            .cmp(&b.delta_bytes)
            .then_with(|| a.group.cmp(&b.group))
    });

    DiskGrowth {
        previous_at: previous.at,
        current_at: current.at,
        total_delta_bytes: signed_diff(current.total_bytes(), previous.total_bytes()),
        safe_delta_bytes: signed_diff(current.safe_bytes, previous.safe_bytes),
        grew,
        shrank,
    }
}

/// Every disk snapshot, oldest first. A missing or unreadable file returns empty (logged);
/// malformed lines are skipped.
pub fn read_snapshots(paths: &AppPaths) -> Vec<DiskSnapshot> {
    let file = paths.growth_file();
    read_json_lines(&file).unwrap_or_else(|e| {
        tracing::warn!("cannot read {}: {e}", file.display());
        Vec::new()
    })
}

/// Appends one snapshot to `data/growth.jsonl`.
pub fn append_snapshot(paths: &AppPaths, snapshot: &DiskSnapshot) -> io::Result<()> {
    append_json_line(&paths.growth_file(), snapshot)
}

/// Growth between the last two snapshots in `snapshots`, if at least two exist.
pub fn diff_latest(snapshots: &[DiskSnapshot]) -> Option<DiskGrowth> {
    let len = snapshots.len();
    if len < 2 {
        return None;
    }
    Some(diff(&snapshots[len - 2], &snapshots[len - 1]))
}

/// Growth between the last two recorded check up snapshots, if at least two exist.
pub fn latest_growth(paths: &AppPaths) -> Option<DiskGrowth> {
    diff_latest(&read_snapshots(paths))
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;
    use crate::model::{Class, Item};

    fn test_item(id: &str, group: Group, class: Class, bytes: u64) -> Item {
        Item {
            id: id.into(),
            group,
            class,
            ticked: class == Class::Safe,
            blocked: None,
            name: id.into(),
            reason: "reason".into(),
            path: PathBuf::from("/tmp/test").join(id),
            bytes_alloc: bytes,
            bytes_logical: bytes,
            newest_mtime: Some(100),
            members: Vec::new(),
        }
    }

    #[test]
    fn from_plan_aggregates_group_bytes_and_skips_empty_groups() {
        let plan = Plan {
            scanned_at: 100,
            root: PathBuf::from("/tmp/test"),
            items: vec![
                test_item("cache:1", Group::Caches, Class::Safe, 400),
                test_item("cache:2", Group::Caches, Class::Safe, 600),
                test_item("log:1", Group::Logs, Class::Review, 250),
                test_item("dev:empty", Group::Developer, Class::Safe, 0),
            ],
            files_seen: 4,
            ..Plan::default()
        };

        let snapshot = DiskSnapshot::from_plan(1_000, &plan);
        assert_eq!(snapshot.at, 1_000);
        assert_eq!(snapshot.safe_bytes, 1_000);
        assert_eq!(snapshot.review_bytes, 250);
        assert_eq!(snapshot.total_bytes(), 1_250);
        assert_eq!(snapshot.groups.get(&Group::Caches), Some(&1_000));
        assert_eq!(snapshot.groups.get(&Group::Logs), Some(&250));
        assert_eq!(snapshot.groups.get(&Group::Developer), None);
    }

    #[test]
    fn diff_sorts_growing_and_shrinking_groups() {
        let prev = DiskSnapshot {
            at: 100,
            safe_bytes: 1_500,
            review_bytes: 500,
            groups: BTreeMap::from([
                (Group::Caches, 1_000),
                (Group::Logs, 500),
                (Group::Developer, 500),
            ]),
        };
        let curr = DiskSnapshot {
            at: 200,
            safe_bytes: 2_300,
            review_bytes: 600,
            groups: BTreeMap::from([
                (Group::Caches, 1_400),
                (Group::Logs, 200),
                (Group::Developer, 500),
                (Group::AiModels, 800),
            ]),
        };

        let growth = diff(&prev, &curr);
        assert_eq!(growth.previous_at, 100);
        assert_eq!(growth.current_at, 200);
        assert_eq!(growth.total_delta_bytes, 900);
        assert_eq!(growth.safe_delta_bytes, 800);
        assert_eq!(
            growth.grew,
            vec![
                GroupGrowth {
                    group: Group::AiModels,
                    previous_bytes: 0,
                    current_bytes: 800,
                    delta_bytes: 800,
                },
                GroupGrowth {
                    group: Group::Caches,
                    previous_bytes: 1_000,
                    current_bytes: 1_400,
                    delta_bytes: 400,
                },
            ]
        );
        assert_eq!(
            growth.shrank,
            vec![GroupGrowth {
                group: Group::Logs,
                previous_bytes: 500,
                current_bytes: 200,
                delta_bytes: -300,
            }]
        );
    }

    #[test]
    fn append_and_latest_growth_tracks_last_two_snapshots() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = AppPaths::under(tmp.path());

        let s1 = DiskSnapshot {
            at: 10,
            safe_bytes: 100,
            review_bytes: 0,
            groups: BTreeMap::from([(Group::Caches, 100)]),
        };
        let s2 = DiskSnapshot {
            at: 20,
            safe_bytes: 250,
            review_bytes: 0,
            groups: BTreeMap::from([(Group::Caches, 250)]),
        };
        let s3 = DiskSnapshot {
            at: 30,
            safe_bytes: 500,
            review_bytes: 50,
            groups: BTreeMap::from([(Group::Caches, 500), (Group::Logs, 50)]),
        };

        append_snapshot(&paths, &s1).unwrap();
        append_snapshot(&paths, &s2).unwrap();
        append_snapshot(&paths, &s3).unwrap();

        let growth = latest_growth(&paths).expect("growth between s2 and s3");
        assert_eq!(growth.previous_at, 20);
        assert_eq!(growth.current_at, 30);
        assert_eq!(growth.total_delta_bytes, 300);
        assert_eq!(growth.safe_delta_bytes, 250);
        assert_eq!(growth.grew.len(), 2);
        assert_eq!(growth.grew[0].group, Group::Caches);
        assert_eq!(growth.grew[0].delta_bytes, 250);
    }

    #[test]
    fn latest_growth_is_none_with_fewer_than_two_snapshots() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = AppPaths::under(tmp.path());
        assert_eq!(latest_growth(&paths), None);

        append_snapshot(
            &paths,
            &DiskSnapshot {
                at: 10,
                safe_bytes: 100,
                review_bytes: 0,
                groups: BTreeMap::from([(Group::Caches, 100)]),
            },
        )
        .unwrap();
        assert_eq!(latest_growth(&paths), None);
    }
}
