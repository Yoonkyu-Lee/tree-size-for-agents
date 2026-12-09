use super::SnapshotInfo;
use serde::{Deserialize, Serialize};

const HOUR: i64 = 3600;
const DAY: i64 = 24 * HOUR;
const DAILY: std::ops::RangeInclusive<i64> = 12 * HOUR..=36 * HOUR;
const WEEKLY: std::ops::RangeInclusive<i64> = 5 * DAY..=9 * DAY;

#[derive(Deserialize, Serialize)]
pub(super) struct Retention {
    pub volume_guid: String,
    pub origin: i64,
    pub archive: Option<String>,
}

impl Retention {
    pub(super) fn retain(&mut self, snapshots: &[SnapshotInfo]) -> Vec<usize> {
        let Some(latest) = snapshots.first() else {
            return Vec::new();
        };
        let mut keep: Vec<_> = (0..snapshots.len().min(2)).collect();
        let at = latest.observed_at;
        if let Some(daily) = closest(snapshots, DAY, 0..=36 * HOUR, None) {
            keep.push(daily);
        }
        // Keep a weekly checkpoint across publications. Once it is too old,
        // prefer a roughly two-day-old candidate so the next checkpoint can mature.
        let current = self
            .archive
            .as_ref()
            .and_then(|id| snapshots.iter().position(|snapshot| &snapshot.id == id));
        let weekly = current
            .filter(|&index| age(at, &snapshots[index]) <= *WEEKLY.end())
            .or_else(|| {
                if at.saturating_sub(self.origin) < 2 * DAY {
                    return None;
                }
                let target = if current.is_some() { 2 * DAY } else { DAY };
                closest(snapshots, target, 0..=*WEEKLY.end(), current)
            });
        self.archive = weekly.map(|index| snapshots[index].id.clone());
        keep.extend(weekly);
        keep.sort_unstable();
        keep.dedup();
        keep
    }
}

pub(super) fn assign_roles(snapshots: &mut [SnapshotInfo]) {
    let daily = closest(snapshots, DAY, DAILY, None);
    let weekly = closest(snapshots, 7 * DAY, WEEKLY, None);
    for (index, role) in [
        (Some(0), "latest"),
        (Some(1), "previous"),
        (daily, "1d"),
        (weekly, "7d"),
    ] {
        if let Some(snapshot) = index.and_then(|index| snapshots.get_mut(index)) {
            snapshot.roles.push(role.to_owned());
        }
    }
}

fn closest(
    snapshots: &[SnapshotInfo],
    target: i64,
    range: std::ops::RangeInclusive<i64>,
    except: Option<usize>,
) -> Option<usize> {
    let at = snapshots.first()?.observed_at;
    snapshots
        .iter()
        .enumerate()
        .skip(1)
        .filter_map(|(index, snapshot)| {
            let actual = age(at, snapshot);
            (Some(index) != except && range.contains(&actual))
                .then_some((actual.abs_diff(target), index))
        })
        .min()
        .map(|(_, index)| index)
}

fn age(at: i64, snapshot: &SnapshotInfo) -> i64 {
    at.saturating_sub(snapshot.observed_at)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn simulate(step: i64, days: i64) -> Vec<(i64, Option<i64>, Option<i64>)> {
        let mut retained = Vec::new();
        let mut policy = Retention {
            volume_guid: "fixture".into(),
            origin: 0,
            archive: None,
        };
        let mut readings = Vec::new();
        for at in (0..=days * DAY).step_by(step as usize) {
            retained.insert(
                0,
                SnapshotInfo {
                    id: at.to_string(),
                    observed_at: at,
                    backend: "mft".into(),
                    stable_file_ids: true,
                    roles: vec![],
                },
            );
            let keep = policy.retain(&retained);
            retained = retained
                .into_iter()
                .enumerate()
                .filter_map(|(index, mut snapshot)| {
                    snapshot.roles.clear();
                    keep.contains(&index).then_some(snapshot)
                })
                .collect::<Vec<_>>();
            assert!(retained.len() <= 4);
            assert_eq!(retained[0].observed_at, at);
            if at > 0 {
                assert_eq!(retained[1].observed_at, at - step);
            }
            assign_roles(&mut retained);
            let actual = |role: &str| {
                retained
                    .iter()
                    .find(|snapshot| snapshot.roles.iter().any(|value| value == role))
                    .map(|snapshot| age(at, snapshot))
            };
            let (daily, weekly) = (actual("1d"), actual("7d"));
            assert!(daily.is_none_or(|actual| DAILY.contains(&actual)));
            assert!(weekly.is_none_or(|actual| WEEKLY.contains(&actual)));
            readings.push((at, daily, weekly));
        }
        readings
    }

    #[test]
    fn hourly_for_ten_days_leaves_day_and_week_baselines() {
        let readings = simulate(HOUR, 10);
        let (_, daily, weekly) = readings.last().copied().unwrap();
        eprintln!("hourly final daily={daily:?} weekly={weekly:?}");
        assert!(daily.is_some_and(|actual| DAILY.contains(&actual)));
        assert!(weekly.is_some_and(|actual| WEEKLY.contains(&actual)));
        assert_eq!(
            readings
                .iter()
                .filter(|(time, daily, _)| *time >= 36 * HOUR && daily.is_none())
                .count(),
            60
        );
    }

    #[test]
    fn daily_for_thirty_days_leaves_day_and_week_baselines() {
        let readings = simulate(DAY, 30);
        let (_, daily, weekly) = readings.last().copied().unwrap();
        eprintln!("daily final daily={daily:?} weekly={weekly:?}");
        assert!(daily.is_some_and(|actual| DAILY.contains(&actual)));
        assert!(weekly.is_some_and(|actual| WEEKLY.contains(&actual)));
        assert_eq!(
            readings
                .iter()
                .filter(|(time, _, weekly)| *time >= 9 * DAY && weekly.is_none())
                .count(),
            9
        );
    }
}
