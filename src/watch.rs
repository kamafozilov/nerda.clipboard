//! The rules of the history thread's look at the pasteboard: when to read it, how long to keep
//! reading a change that has nothing on it yet, and which reads become history. The thread
//! feeds it the change count, what a read found and the time; nothing here touches the
//! pasteboard or the clock.

use std::time::Duration;

use crate::pasteboard::{Capture, Read};

/// How often the pasteboard's change count is checked; macOS has no change notification.
pub const POLL: Duration = Duration::from_millis(200);
/// Chromium clears the pasteboard first and writes the copy later under the same change count:
/// tens of milliseconds later for text, seconds for a large image it has to encode. So a change
/// that reads as nothing is read again: this often at first, then at the usual pace, for as
/// long as `BLANK_WAIT` while the pasteboard has no types and `EMPTY_WAIT` once it has some.
pub const RETRY: Duration = Duration::from_millis(40);
pub const EMPTY_WAIT: Duration = Duration::from_secs(2);
pub const BLANK_WAIT: Duration = Duration::from_secs(60);

/// What the history thread knows about the pasteboard between looks. Times are measured from
/// any fixed start, such as when the thread began.
pub struct Watch {
    /// The change count last seen: what was copied up to it is not recorded again.
    seen: isize,
    paused: bool,
    /// When the current change was first seen, while it still reads as nothing.
    since: Option<Duration>,
    /// Bundle ids whose copies are never recorded.
    ignored_apps: Vec<String>,
}

impl Watch {
    /// Starts at change `count`: what was copied before launch isn't recorded.
    pub fn new(count: isize, ignored_apps: Vec<String>) -> Watch {
        Watch { seen: count, paused: false, since: None, ignored_apps }
    }

    /// How long to wait before the next look.
    pub fn pace(&self, now: Duration) -> Duration {
        if self.since.is_some_and(|since| now.saturating_sub(since) < EMPTY_WAIT) { RETRY } else { POLL }
    }

    /// This app wrote the pasteboard to paste, leaving it at change `count`: not a copy.
    pub fn wrote(&mut self, count: isize) {
        self.skip_to(count);
    }

    /// Recording stops or starts again at change `count`. Copies made while paused stay
    /// unrecorded after it ends.
    pub fn pause(&mut self, on: bool, count: isize) {
        self.paused = on;
        self.skip_to(count);
    }

    fn skip_to(&mut self, count: isize) {
        if count != self.seen {
            self.since = None;
        }
        self.seen = count;
    }

    /// One look at a pasteboard at change `count`: `read` is called only when there is
    /// something to read, and the copy it found comes back when it should be recorded.
    pub fn look(&mut self, count: isize, now: Duration, read: impl FnOnce() -> Read) -> Option<Capture> {
        if count != self.seen {
            crate::debug(|| format!("pasteboard changed: {} -> {count}", self.seen));
            self.seen = count;
            self.since = (!self.paused).then_some(now);
        }
        let since = self.since?;
        let waited = now.saturating_sub(since);
        match read() {
            Read::Captured(capture) => {
                crate::debug(|| format!("recorded change {count} after {:.0} ms", waited.as_secs_f64() * 1e3));
                self.since = None;
                let ignored = self.ignored_apps.iter().any(|id| id.eq_ignore_ascii_case(&capture.bundle_id));
                (!ignored).then_some(capture)
            }
            Read::Skipped => {
                self.since = None;
                None
            }
            found @ (Read::Empty | Read::Blank) => {
                let limit = if matches!(found, Read::Blank) { BLANK_WAIT } else { EMPTY_WAIT };
                if waited > limit {
                    crate::debug(|| format!("change {count} brought nothing to record"));
                    self.since = None;
                }
                None
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Kind;

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    fn copy_from(bundle_id: &str) -> Read {
        Read::Captured(Capture {
            kind: Kind::Text,
            text: "copied".to_owned(),
            color: None,
            reps: Vec::new(),
            app_name: String::new(),
            app_path: String::new(),
            bundle_id: bundle_id.to_owned(),
        })
    }

    fn copy() -> Read {
        copy_from("com.example.editor")
    }

    fn not_read() -> Read {
        panic!("the pasteboard was read")
    }

    fn watch() -> Watch {
        Watch::new(1, vec!["com.example.Passwords".to_owned()])
    }

    #[test]
    fn a_copy_is_recorded_once() {
        let mut w = watch();
        assert!(w.look(1, ms(0), not_read).is_none(), "what was there at launch is not read");
        assert!(w.look(2, ms(200), copy).is_some());
        assert!(w.look(2, ms(400), not_read).is_none(), "the same change is not read again");
    }

    /// Looks at change 2 for two minutes, at the pace the watch asks for, as the history thread
    /// does: when the copy was recorded, if it was.
    fn recorded_at(w: &mut Watch, on_pasteboard: impl Fn(u64) -> Read) -> Option<u64> {
        let mut now = 0;
        while now <= 120_000 {
            if w.look(2, ms(now), || on_pasteboard(now)).is_some() {
                return Some(now);
            }
            now += w.pace(ms(now)).as_millis() as u64;
        }
        None
    }

    /// ef55369: Chromium clears the pasteboard, then writes the copy under the same change
    /// count, up to seconds later for a large image. A read in that gap used to lose the copy.
    #[test]
    fn a_copy_that_reaches_the_pasteboard_after_it_was_cleared_is_still_recorded() {
        for (blank, arrives) in [(true, 56), (true, 30_000), (false, 1_500)] {
            let at = recorded_at(&mut watch(), |now| match now {
                _ if now >= arrives => copy(),
                _ if blank => Read::Blank,
                _ => Read::Empty,
            });
            let at = at.unwrap_or_else(|| panic!("a copy arriving after {arrives} ms was lost"));
            assert!(at - arrives < POLL.as_millis() as u64, "a copy arriving after {arrives} ms was recorded only at {at} ms");
        }
    }

    #[test]
    fn a_change_is_read_again_quickly_at_first_then_at_the_usual_pace() {
        let mut w = watch();
        assert_eq!(w.pace(ms(0)), POLL, "nothing to wait for");
        w.look(2, ms(0), || Read::Blank);
        assert_eq!(w.pace(ms(40)), RETRY);
        assert_eq!(w.pace(ms(1_999)), RETRY);
        assert_eq!(w.pace(ms(2_000)), POLL);
        w.look(2, ms(2_000), copy);
        assert_eq!(w.pace(ms(2_040)), POLL, "the copy came; nothing to wait for");
    }

    #[test]
    fn a_change_that_never_brings_anything_is_given_up() {
        for (blank, limit) in [(false, EMPTY_WAIT), (true, BLANK_WAIT)] {
            let limit = limit.as_millis() as u64;
            let arriving = |arrives: u64| {
                move |now: u64| match now {
                    _ if now >= arrives => copy(),
                    _ if blank => Read::Blank,
                    _ => Read::Empty,
                }
            };
            assert!(recorded_at(&mut watch(), arriving(limit - 100)).is_some(), "a copy arriving just before {limit} ms is recorded");
            assert_eq!(recorded_at(&mut watch(), arriving(limit + 300)), None, "a change is given up after {limit} ms");
        }
    }

    #[test]
    fn a_private_copy_ends_the_wait_without_recording() {
        let mut w = watch();
        assert!(w.look(2, ms(0), || Read::Skipped).is_none());
        assert!(w.look(2, ms(40), not_read).is_none());
    }

    #[test]
    fn copies_from_ignored_apps_are_not_recorded() {
        let mut w = watch();
        assert!(w.look(2, ms(0), || copy_from("com.example.passwords")).is_none(), "bundle ids match in any case");
        assert!(w.look(2, ms(200), not_read).is_none());
        assert!(w.look(3, ms(400), copy).is_some(), "other apps still are");
    }

    #[test]
    fn copies_made_while_paused_are_never_recorded() {
        let mut w = watch();
        w.pause(true, 1);
        assert!(w.look(2, ms(0), not_read).is_none());
        // Copy 3 is made while paused, and recording resumes before the next look.
        w.pause(false, 3);
        assert!(w.look(3, ms(200), not_read).is_none(), "a copy made while paused stays out");
        assert!(w.look(4, ms(400), copy).is_some(), "the next copy is recorded");
    }

    #[test]
    fn the_apps_own_paste_is_not_read_as_a_copy() {
        let mut w = watch();
        w.wrote(2);
        assert!(w.look(2, ms(0), not_read).is_none());
        w.look(3, ms(200), || Read::Blank);
        w.wrote(4);
        assert!(w.look(4, ms(240), not_read).is_none(), "a paste also ends the wait for a late copy");
        assert_eq!(w.pace(ms(240)), POLL);
    }
}
