//! 用相邻的稳定进度复核等待是否被后续下载补回，正常区间只保存端点。
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Position {
    At(i64),
    Gap,
    Unclear,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub(super) struct ChatClock {
    processes: BTreeMap<u32, Process>,
}

const JITTER: i64 = 2000;
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Process {
    start: i64,
    last: i64,
    progress: i64,
    advanced: i64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    jumps: Vec<(i64, i64)>,
    stalls: Vec<Pause>,
    bad: Option<i64>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Pause {
    from: i64,
    until: i64,
    missing: i64,
    before: i64,
    settled: bool,
}

impl ChatClock {
    pub(super) fn observe(&mut self, part: u32, wall: i64, media: i64) {
        if media <= 0 || wall <= 0 {
            return;
        }
        let p = self.processes.entry(part).or_insert_with(|| Process {
            start: wall - media,
            last: wall,
            progress: media,
            advanced: wall,
            jumps: if media >= super::chat_gaps::MIN_GAP {
                vec![(0, media)]
            } else {
                vec![]
            },
            stalls: vec![],
            bad: None,
        });
        if wall < p.last || media < p.progress {
            return;
        }
        if wall - p.last > 120_000 && ((wall - p.last) - (media - p.progress)).abs() > 60_000 {
            p.bad.get_or_insert(p.last);
        }
        if media == p.progress {
            if wall - p.advanced >= JITTER {
                if let Some(s) = p.stalls.last_mut().filter(|s| s.from == p.advanced) {
                    s.missing += wall - s.until;
                    s.until = wall;
                } else {
                    p.stalls.push(Pause {
                        before: p.stalls.last().map_or(0, |s| s.before + s.missing),
                        from: p.advanced,
                        until: wall,
                        missing: wall - p.advanced,
                        settled: false,
                    })
                }
            }
        } else {
            let elapsed = wall - p.last;
            let growth = media - p.progress;
            if growth >= super::chat_gaps::MIN_GAP {
                if let Some(last) = p
                    .jumps
                    .last_mut()
                    .filter(|last| p.progress - last.1 <= 4000)
                {
                    last.1 = media;
                } else {
                    p.jumps.push((p.progress, media));
                }
            }

            if elapsed - growth >= JITTER && p.advanced == p.last {
                // 只有两个端点，不能猜测具体丢了哪几秒。
                p.stalls.push(Pause {
                    from: p.last,
                    until: wall,
                    before: p.stalls.last().map_or(0, |s| s.before + s.missing),
                    missing: elapsed - growth,
                    settled: false,
                });
            }
            // 积压有时分多批到达。仅用该批超出的进度补已经观测到的停顿，
            // 不把启动时下载的缓冲量留给未来的停顿。
            let mut credit = (growth - elapsed).max(0);
            while credit > 0 {
                let Some(s) = p.stalls.last_mut() else { break };
                if credit >= s.missing {
                    credit -= s.missing;
                    p.stalls.pop();
                } else {
                    s.missing -= credit;
                    break;
                }
            }
            // 单次突增无法证明已稳定。需要一段接近正常速率的后续观测。
            if (growth - elapsed).abs() <= 500 {
                for s in p.stalls.iter_mut().rev().take_while(|s| !s.settled) {
                    if wall - s.until >= JITTER {
                        s.settled = true;
                    }
                }
            }
            p.advanced = wall;
            p.progress = media;
        }
        p.last = wall;
    }
    pub(super) fn position(&self, part: u32, wall: i64) -> Option<Position> {
        let p = self.processes.get(&part)?;
        if wall < p.start || wall > p.last {
            return None;
        }
        if p.bad.is_some_and(|w| wall >= w) {
            return Some(Position::Unclear);
        }
        let mut ms = wall - p.start;
        if let Some(i) = p.stalls.partition_point(|s| s.from < wall).checked_sub(1) {
            let s = &p.stalls[i];
            if !s.settled {
                return Some(Position::Unclear);
            }
            if wall < s.until {
                return Some(if s.missing == s.until - s.from {
                    Position::Gap
                } else {
                    Position::Unclear
                });
            }
            ms -= s.before + s.missing;
        }
        Some(if ms >= 0 && ms <= p.progress {
            Position::At(ms)
        } else {
            Position::Unclear
        })
    }
    /// 若等待起止与两轨共同的时间戳空洞相符，这段时间在成片中仍然存在。
    /// 只核销对应停顿，保留此前和后续真正少录的时长。
    pub(super) fn reconcile_gaps(&mut self, part: u32, offset: i64, gaps: &[(i64, i64)]) {
        let Some(p) = self.processes.get_mut(&part) else {
            return;
        };
        if p.bad.is_some() || p.stalls.is_empty() {
            return;
        }
        // 采集按一秒轮询。首尾都能对齐才是同一段，单边相交不作为依据。
        const POLL_MS: u64 = 1000;
        let mut before = 0;
        p.stalls.retain_mut(|stall| {
            let from = stall.from - p.start - before + offset;
            let until = stall.until - p.start - before + offset;
            let i = gaps.partition_point(|&(_, b)| b <= from);
            if gaps
                .get(i)
                .is_some_and(|&(a, b)| from.abs_diff(a) <= POLL_MS && until.abs_diff(b) <= POLL_MS)
            {
                return false;
            }
            stall.before = before;
            before += stall.missing;
            true
        });
    }

    pub(super) fn jumps(&self, part: u32) -> &[(i64, i64)] {
        self.processes
            .get(&part)
            .map_or(&[], |p| p.jumps.as_slice())
    }

    pub(super) fn interrupted(&self) -> bool {
        self.processes
            .values()
            .any(|p| p.bad.is_some() || !p.stalls.is_empty())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const S: i64 = 1000;

    fn feed(clock: &mut ChatClock, samples: &[(i64, i64)]) {
        for &(wall, media) in samples {
            clock.observe(0, wall, media);
        }
    }

    #[test]
    fn full_backfill_restores_original_mapping() {
        let mut c = ChatClock::default();
        feed(
            &mut c,
            &[
                (60 * S, 60 * S),
                (65 * S, 60 * S),
                (70 * S, 60 * S),
                (70 * S + 500, 70 * S + 500),
            ],
        );
        assert_eq!(c.position(0, 65 * S), Some(Position::At(65 * S)));
        assert_eq!(
            c.position(0, 70 * S + 500),
            Some(Position::At(70 * S + 500))
        );
        assert!(!c.interrupted());
    }

    #[test]
    fn late_batches_after_settlement_only_move_forward() {
        let mut c = ChatClock::default();
        feed(
            &mut c,
            &[
                (60 * S, 60 * S),
                (65 * S, 60 * S),
                (70 * S, 60 * S),
                (70 * S + 500, 66 * S),
                (71 * S, 66 * S + 500),
                (72 * S + 500, 68 * S),
            ],
        );
        assert!(c.interrupted());
        assert_eq!(c.position(0, 65 * S), Some(Position::Unclear));
        assert_eq!(c.position(0, 68 * S), Some(Position::Unclear));
        assert_eq!(c.position(0, 72 * S + 500), Some(Position::At(68 * S)));
        feed(
            &mut c,
            &[
                (85 * S, 80 * S + 500),
                (90 * S, 85 * S + 500),
                (90 * S + 500, 90 * S + 500),
            ],
        );
        assert!(!c.interrupted());
        assert_eq!(c.position(0, 65 * S), Some(Position::At(65 * S)));
        assert_eq!(
            c.position(0, 72 * S + 500),
            Some(Position::At(72 * S + 500))
        );
    }

    #[test]
    fn multiple_stalls_deduct_independently() {
        let mut c = ChatClock::default();
        feed(
            &mut c,
            &[
                (60 * S, 60 * S),
                (65 * S, 60 * S),
                (70 * S, 60 * S),
                (80 * S, 70 * S),
                (85 * S, 70 * S),
                (90 * S, 70 * S),
                (95 * S, 75 * S),
                (100 * S, 80 * S),
            ],
        );
        assert_eq!(c.position(0, 59 * S), Some(Position::At(59 * S)));
        assert_eq!(c.position(0, 65 * S), Some(Position::Gap));
        assert_eq!(c.position(0, 75 * S), Some(Position::At(65 * S)));
        assert_eq!(c.position(0, 85 * S), Some(Position::Gap));
        assert_eq!(c.position(0, 92 * S), Some(Position::At(72 * S)));
        assert_eq!(c.position(0, 100 * S), Some(Position::At(80 * S)));
        assert!(c.interrupted());
    }

    #[test]
    fn next_stall_closes_previous_unconfirmed_stall() {
        let mut c = ChatClock::default();
        feed(
            &mut c,
            &[
                (60_000, 60_000),
                (65_000, 60_000),
                (66_000, 65_200),
                (67_000, 65_200),
                (68_000, 65_200),
                (70_000, 65_200),
                (71_000, 66_200),
                (72_500, 67_700),
            ],
        );
        assert_eq!(c.position(0, 60_500), Some(Position::Unclear));
        assert_eq!(c.position(0, 65_500), Some(Position::At(64_700)));
        assert_eq!(c.position(0, 67_000), Some(Position::Gap));
        assert_eq!(c.position(0, 69_500), Some(Position::Gap));
        assert_eq!(c.position(0, 70_000), Some(Position::At(65_200)));
        assert_eq!(c.position(0, 71_000), Some(Position::At(66_200)));
    }

    #[test]
    fn single_burst_does_not_confirm_recovery() {
        let mut c = ChatClock::default();
        feed(
            &mut c,
            &[
                (60 * S, 60 * S),
                (65 * S, 60 * S),
                (70 * S, 60 * S),
                (75 * S, 71 * S),
            ],
        );
        assert!(c.interrupted());
        assert_eq!(c.position(0, 65 * S), Some(Position::Unclear));
        assert_eq!(c.position(0, 75 * S), Some(Position::Unclear));
        feed(&mut c, &[(76 * S, 72 * S)]);
        assert_eq!(c.position(0, 65 * S), Some(Position::Unclear));
        assert_eq!(c.position(0, 75 * S), Some(Position::At(71 * S)));
        assert_eq!(c.position(0, 76 * S), Some(Position::At(72 * S)));
    }

    #[test]
    fn burst_excess_does_not_hide_later_stall() {
        let mut c = ChatClock::default();
        feed(
            &mut c,
            &[
                (60_000, 60_000),
                (70_000, 60_000),
                (70_500, 90_000),
                (80_000, 99_500),
                (90_000, 99_500),
                (95_000, 104_500),
            ],
        );
        assert_eq!(c.position(0, 75_000), Some(Position::At(75_000)));
        assert_eq!(c.position(0, 85_000), Some(Position::Gap));
        assert_eq!(c.position(0, 92_000), Some(Position::At(82_000)));
        assert_eq!(c.position(0, 95_000), Some(Position::At(85_000)));
        assert!(c.interrupted());
    }

    #[test]
    fn media_holes_do_not_subtract_the_same_wait_twice_or_hide_other_losses() {
        let mut c = ChatClock::default();
        feed(
            &mut c,
            &[
                (1000, 1000),
                (4053, 3584),
                (8046, 3584),
                (9200, 8061),
                (11978, 10839),
            ],
        );
        assert!(c.interrupted());
        c.reconcile_gaps(0, 0, &[(4021, 8021)]);
        assert_eq!(c.position(0, 9371), Some(Position::At(9371)));
        assert!(!c.interrupted());
        let mut c = ChatClock::default();
        feed(
            &mut c,
            &[
                (10000, 10000),
                (14000, 10000),
                (20000, 16000),
                (24000, 16000),
                (28000, 21000),
                (33000, 26000),
                (37000, 26000),
                (42000, 31000),
            ],
        );
        // 本进程之前另有 6 秒。中间一次停顿已在文件中占时，其余两次为实缺。
        c.reconcile_gaps(0, 6000, &[(22000, 26000)]);
        assert_eq!(c.position(0, 12000), Some(Position::Gap));
        assert_eq!(c.position(0, 22000), Some(Position::At(18000)));
        assert_eq!(c.position(0, 35000), Some(Position::Gap));
        assert_eq!(c.position(0, 38000), Some(Position::At(30000)));
        assert_eq!(c.position(0, 41000), Some(Position::Unclear));
    }

    #[test]
    fn backward_samples_do_not_rewind_clock() {
        let mut c = ChatClock::default();
        feed(
            &mut c,
            &[
                (60 * S, 60 * S),
                (70 * S, 60 * S),
                (80 * S, 70 * S),
                (75 * S, 65 * S),
                (85 * S, 65 * S),
                (90 * S, 80 * S),
            ],
        );
        assert_eq!(c.position(0, 65 * S), Some(Position::Gap));
        assert_eq!(c.position(0, 75 * S), Some(Position::At(65 * S)));
        assert_eq!(c.position(0, 85 * S), Some(Position::At(75 * S)));
        assert_eq!(c.position(0, 91 * S), None);
    }

    #[test]
    fn large_wall_jump_marks_region_unclear() {
        let mut c = ChatClock::default();
        feed(
            &mut c,
            &[
                (60 * S, 60 * S),
                (100 * S, 100 * S),
                (300 * S, 120 * S),
                (500 * S, 320 * S),
            ],
        );
        assert_eq!(c.position(0, 90 * S), Some(Position::At(90 * S)));
        assert_eq!(c.position(0, 99 * S), Some(Position::At(99 * S)));
        assert_eq!(c.position(0, 100 * S), Some(Position::Unclear));
        assert_eq!(c.position(0, 350 * S), Some(Position::Unclear));
        assert!(c.interrupted());
    }
}
