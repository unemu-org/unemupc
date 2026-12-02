// SPDX-License-Identifier: AGPL-3.0-or-later
//! Display refresh and picture deadlines in the session's host epoch.
//! See backlog/docs/architecture.md § Contracts and ownership.

use std::time::Duration;

pub fn period(millihertz: Option<u32>) -> Duration {
    Duration::from_nanos(
        1_000_000_000_000 / u64::from(millihertz.filter(|hz| *hz > 0).unwrap_or(60_000)),
    )
}

#[derive(Debug, PartialEq, Eq)]
pub struct Plan {
    pub select: bool,
    pub select_at: Duration,
    pub next_refresh: Duration,
    pub wake: Option<Duration>,
}

/// A due deadline asks for selection, not an unconditional repaint. Between
/// refreshes, epoch zero drains only immediate updates: timed pictures carry
/// the session's positive presentation latency. At a refresh, select for that
/// tick so late wakes cannot pull in a picture due after it. An idle window
/// only drains remaining timed pictures.
pub fn plan(
    now: Duration,
    period: Duration,
    next_refresh: Duration,
    next_due: Option<Duration>,
    active: bool,
) -> Plan {
    let select = (active && now >= next_refresh) || next_due.is_some_and(|due| due <= now);
    let tick = now.as_nanos() / period.as_nanos();
    let select_at = if next_refresh <= now {
        Duration::from_nanos(u64::try_from(tick * period.as_nanos()).unwrap_or(u64::MAX))
    } else {
        Duration::ZERO
    };
    let next_refresh = if next_refresh <= now {
        Duration::from_nanos(u64::try_from((tick + 1) * period.as_nanos()).unwrap_or(u64::MAX))
    } else {
        next_refresh
    };
    // A busy non-blocking selection may leave an overdue hint. Retry at the
    // next refresh rather than repeatedly scheduling a timer in the past.
    let due = next_due.map(|due| if due <= now { next_refresh } else { due });
    Plan {
        select,
        select_at,
        next_refresh,
        wake: match (active.then_some(next_refresh), due) {
            (Some(refresh), Some(due)) => Some(refresh.min(due)),
            (refresh, due) => refresh.or(due),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::screen::{apply_presentation, Shown};
    use machine_view::threaded::{PictureUpdate, PublishedPicture};
    use std::collections::VecDeque;
    use unemu_core_api::FrameArea;

    fn ms(value: u64) -> Duration {
        Duration::from_millis(value)
    }

    #[test]
    fn monitor_rate_and_unavailable_or_zero_rate() {
        assert_eq!(period(Some(144_000)), Duration::from_nanos(6_944_444));
        assert_eq!(period(Some(59_940)), Duration::from_nanos(16_683_350));
        assert_eq!(period(None), period(Some(60_000)));
        assert_eq!(period(Some(0)), period(None));
    }

    #[test]
    fn due_wakes_and_proxy_events_redraw_timed_pictures_only_at_refresh_ticks() {
        let period = period(Some(60_000));
        let picture = |serial| PublishedPicture {
            width: 1,
            height: 1,
            pixels: vec![serial as u32].into(),
            aspect: (1, 1),
            serial,
            visible: FrameArea::new(0, 0, 1, 1),
        };
        for active in [true, false] {
            let mut queued = VecDeque::from([
                (ms(68), picture(1)),
                (ms(74), picture(2)),
                (ms(82), picture(3)),
                (period * 6 + Duration::from_micros(500), picture(4)),
            ]);
            let mut cache = Some(picture(0));
            let mut painted = Some(Shown::new(cache.as_ref(), 1, 1));
            let mut next_refresh = period * 4;
            let mut next_due = queued.front().map(|(due, _)| *due);
            let mut redraws = Vec::new();
            for (now, proxy, expected_serial) in [
                (period * 4, false, 0),
                (ms(68), false, 0),
                (ms(70), true, 0),
                (ms(74), true, 0),
                (ms(80), true, 0),
                (ms(82), true, 0),
                (period * 5, false, 3),
                (period * 6 + ms(1), false, 3),
                (period * 7, false, 4),
            ] {
                let schedule = plan(now, period, next_refresh, next_due, active);
                next_refresh = schedule.next_refresh;
                if proxy || schedule.select {
                    let mut update = PictureUpdate::Keep;
                    while queued
                        .front()
                        .is_some_and(|(due, _)| *due <= schedule.select_at)
                    {
                        update = PictureUpdate::Replace(queued.pop_front().unwrap().1);
                    }
                    next_due = queued.front().map(|(due, _)| *due);
                    if apply_presentation(&mut cache, &mut painted, update, 1, 1) {
                        redraws.push(now);
                        painted = Some(Shown::new(cache.as_ref(), 1, 1));
                    }
                }
                assert_eq!(
                    cache.as_ref().unwrap().serial,
                    expected_serial,
                    "at {now:?}"
                );
                let sleep = plan(now, period, next_refresh, next_due, active);
                assert!(sleep.wake.is_none_or(|wake| wake > now));
                assert_eq!(sleep.wake.is_none(), !active && queued.is_empty());
            }
            assert_eq!(redraws, [period * 5, period * 7]);
        }
    }

    #[test]
    fn wakes_for_the_earlier_refresh_or_picture() {
        let refresh_first = plan(ms(10), ms(16), ms(16), Some(ms(40)), true);
        assert!(!refresh_first.select);
        assert_eq!(refresh_first.wake, Some(ms(16)));
        let picture_first = plan(ms(10), ms(16), ms(16), Some(ms(12)), true);
        assert!(!picture_first.select);
        assert_eq!(picture_first.wake, Some(ms(12)));
        assert!(plan(ms(12), ms(16), ms(16), Some(ms(12)), true).select);
        assert!(plan(ms(16), ms(16), ms(16), None, true).select);
    }

    #[test]
    fn refresh_continues_without_queued_frames_and_skips_missed_ticks() {
        let late = plan(ms(51), ms(16), ms(16), None, true);
        assert!(late.select);
        assert_eq!(late.next_refresh, ms(64));
        assert_eq!(late.wake, Some(ms(64)));
        let early = plan(ms(52), ms(16), late.next_refresh, None, true);
        assert!(!early.select);
        assert_eq!(early.wake, Some(ms(64)));
    }

    #[test]
    fn paused_occluded_or_halted_window_sleeps_after_draining_final_picture() {
        let idle = plan(ms(50), ms(16), ms(16), None, false);
        assert!(!idle.select);
        assert_eq!(idle.wake, None);
        let final_picture = plan(ms(50), ms(16), ms(16), Some(ms(80)), false);
        assert_eq!(final_picture.wake, Some(ms(80)));
        assert!(!final_picture.select);
        assert!(plan(ms(80), ms(16), ms(64), Some(ms(80)), false).select);
        assert_eq!(plan(ms(80), ms(16), ms(64), None, false).wake, None);
    }

    #[test]
    fn busy_selection_retries_in_the_future_instead_of_spinning() {
        let busy = plan(ms(50), ms(16), ms(64), Some(ms(40)), false);
        assert!(busy.select);
        assert_eq!(busy.wake, Some(ms(64)));
    }
}
