//! Steam hidraw suppression while the Gamescope controller overlay is active.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fs;

use crate::hidraw::{HidrawBlocker, MAX_BLOCKED_PIDS};

/// Dropping it ends any suppression.
#[derive(Default)]
pub struct SteamBlocker {
    /// Attached only while Steam is blocked, so an idle system runs no hook.
    hidraw: Option<HidrawBlocker>,
    /// Setup failed: warn once per capture instead of on every refresh.
    unavailable: bool,
}

impl SteamBlocker {
    /// Blocks Steam and its descendants from reading hidraw while the overlay
    /// owns controller input. The daemon derives PIDs itself; no socket client
    /// can nominate arbitrary processes for BPF blocking.
    pub fn block(&mut self) {
        if self.hidraw.is_none() && !self.unavailable {
            match HidrawBlocker::new() {
                Ok(hidraw) => self.hidraw = Some(hidraw),
                Err(error) => {
                    self.unavailable = true;
                    tracing::warn!(%error, "Steam hidraw suppression is unavailable");
                }
            }
        }
        let Some(hidraw) = &mut self.hidraw else {
            return;
        };
        let pids = steam_family();
        if pids.len() > MAX_BLOCKED_PIDS {
            tracing::warn!(
                count = pids.len(),
                "Steam process tree exceeds BPF blocker capacity; only the {MAX_BLOCKED_PIDS} PIDs nearest the root are blocked"
            );
        }
        if let Err(error) = hidraw.set_blocked_pids(pids) {
            tracing::warn!(%error, "could not block Steam hidraw reads");
        }
    }

    pub fn unblock(&mut self) {
        self.hidraw = None;
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct Process {
    pid: u32,
    parent: u32,
    comm: String,
}

fn steam_family() -> Vec<u32> {
    let Ok(entries) = fs::read_dir("/proc") else {
        return Vec::new();
    };
    let processes: Vec<_> = entries
        .flatten()
        .filter_map(|entry| entry.file_name().to_string_lossy().parse::<u32>().ok())
        .filter_map(read_process)
        .collect();
    steam_family_from_processes(&processes)
}

fn read_process(pid: u32) -> Option<Process> {
    let base = format!("/proc/{pid}");
    let comm = fs::read_to_string(format!("{base}/comm"))
        .ok()?
        .trim()
        .to_owned();
    let status = fs::read_to_string(format!("{base}/status")).ok()?;
    let parent = status
        .lines()
        .find_map(|line| line.strip_prefix("PPid:\t"))?
        .trim()
        .parse()
        .ok()?;
    Some(Process { pid, parent, comm })
}

/// Steam roots, then their descendants breadth-first, so truncating to the BPF
/// map capacity keeps ancestors regardless of PID order.
fn steam_family_from_processes(processes: &[Process]) -> Vec<u32> {
    let mut children = BTreeMap::<u32, Vec<u32>>::new();
    let mut queue = VecDeque::new();
    for process in processes {
        children
            .entry(process.parent)
            .or_default()
            .push(process.pid);
        if process.comm == "steam" {
            queue.push_back(process.pid);
        }
    }

    let mut seen = BTreeSet::new();
    let mut result = Vec::new();
    while let Some(pid) = queue.pop_front() {
        if !seen.insert(pid) {
            continue;
        }
        result.push(pid);
        if let Some(next) = children.get(&pid) {
            queue.extend(next);
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn includes_all_steam_descendants_without_unrelated_processes() {
        let processes = [
            Process {
                pid: 10,
                parent: 1,
                comm: "steam".into(),
            },
            Process {
                pid: 11,
                parent: 10,
                comm: "steamwebhelper".into(),
            },
            Process {
                pid: 12,
                parent: 11,
                comm: "game".into(),
            },
            Process {
                pid: 13,
                parent: 1,
                comm: "other".into(),
            },
        ];
        assert_eq!(steam_family_from_processes(&processes), [10, 11, 12]);
    }

    #[test]
    fn bpf_capacity_truncation_keeps_the_steam_root_after_pid_wrap() {
        // After PID wrap the long-lived root outnumbers its children, so an
        // ascending-PID cut at the 64-entry BPF map would drop it.
        let processes: Vec<_> = std::iter::once(Process {
            pid: 50_000,
            parent: 1,
            comm: "steam".into(),
        })
        .chain((2..=80).map(|pid| Process {
            pid,
            parent: 50_000,
            comm: "steamwebhelper".into(),
        }))
        .collect();
        let family = steam_family_from_processes(&processes);
        assert!(
            family
                .into_iter()
                .take(MAX_BLOCKED_PIDS)
                .any(|pid| pid == 50_000)
        );
    }
}
