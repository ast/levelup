//! The hold-to-forget gesture, as a small state machine with no terminal or
//! clock of its own (the caller passes `now`), so its safety properties are
//! unit-tested rather than argued.
//!
//! Forgetting a bond is destructive, so it takes a sustained hold instead of a
//! yes/no dialog. The properties this module guarantees:
//!
//! * **A tap never fires.** Firing requires at least one auto-repeat, which a
//!   terminal only sends for a key that is really being held. This holds even
//!   if the key-release event is lost (focus change mid-press).
//! * **It only ever forgets the device it was armed on.** If the selection
//!   changes mid-hold the gesture is cancelled and latched until release.
//! * **One hold forgets one device.** After firing it is latched until the key
//!   is let go.
//!
//! Release is detected two ways: a real key-up event (Kitty keyboard protocol,
//! instant) and, everywhere, a gap in the auto-repeat stream.

use std::time::{Duration, Instant};

/// How long the key must be held before the forget fires.
pub const HOLD: Duration = Duration::from_millis(650);
/// Before the first auto-repeat arrives we can't tell a hold from a tap, so
/// wait this long for it (longer than any sane key-repeat delay) before
/// concluding the key was let go.
const FIRST_REPEAT_GRACE: Duration = Duration::from_millis(1000);
/// Once repeats are flowing, a gap this long means the key was released.
/// Comfortably above the interval of even a slow repeat rate.
const REPEAT_GAP: Duration = Duration::from_millis(300);

pub struct Hold {
    /// `(started, address)` while a hold is in progress.
    armed: Option<(Instant, String)>,
    /// Last press/repeat of the key.
    last: Instant,
    /// Has an auto-repeat been seen since arming?
    repeated: bool,
    /// Latched after a fire or a cancel; cleared only by release.
    consumed: bool,
}

impl Hold {
    pub fn new(now: Instant) -> Self {
        Self {
            armed: None,
            last: now,
            repeated: false,
            consumed: false,
        }
    }

    /// A press or auto-repeat of the hold key. `target` is the device selected
    /// right now; it is only used when this press starts a new hold.
    pub fn press(&mut self, now: Instant, target: Option<String>) {
        self.last = now;
        if self.consumed {
            return;
        }
        match self.armed {
            Some(_) => self.repeated = true,
            None => {
                self.armed = target.map(|t| (now, t));
                self.repeated = false;
            }
        }
    }

    /// A real key-up event: ends the gesture and clears the latch.
    pub fn release(&mut self) {
        self.armed = None;
        self.consumed = false;
    }

    /// Advance the gesture. `selected` is the currently selected device.
    /// Returns the address to forget, at most once per hold.
    pub fn tick(&mut self, now: Instant, selected: Option<&str>) -> Option<String> {
        // Release by silence: no press/repeat for longer than a held key
        // would leave.
        let gap = if self.repeated {
            REPEAT_GAP
        } else {
            FIRST_REPEAT_GRACE
        };
        if now.duration_since(self.last) > gap {
            self.release();
            return None;
        }
        let (start, target) = self.armed.as_ref()?;
        // The selection moved off the armed device (list reordered, device
        // vanished, query edited): cancel, and stay cancelled until release so
        // the still-held key can't re-arm on whatever is selected now.
        if selected != Some(target.as_str()) {
            self.armed = None;
            self.consumed = true;
            return None;
        }
        if self.repeated && now.duration_since(*start) >= HOLD {
            let target = self.armed.take().map(|(_, t)| t);
            self.consumed = true;
            return target;
        }
        None
    }

    /// `(address, fraction complete)` while a hold is in progress, for the
    /// meter.
    pub fn progress(&self, now: Instant) -> Option<(&str, f32)> {
        self.armed.as_ref().map(|(start, target)| {
            let frac = now.duration_since(*start).as_secs_f32() / HOLD.as_secs_f32();
            (target.as_str(), frac.clamp(0.0, 1.0))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const A: &str = "AA:AA:AA:AA:AA:AA";
    const B: &str = "BB:BB:BB:BB:BB:BB";

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    /// Hold the key from `t0`: a press, then repeats every 30 ms starting
    /// after a 500 ms repeat delay, ticking as we go. Returns every fire.
    fn hold(h: &mut Hold, t0: Instant, for_ms: u64, selected: &str) -> Vec<String> {
        let mut fired = Vec::new();
        h.press(t0, Some(selected.to_string()));
        let mut t = 0;
        while t <= for_ms {
            if t >= 500 && t % 30 == 0 {
                h.press(t0 + ms(t), Some(selected.to_string()));
            }
            fired.extend(h.tick(t0 + ms(t), Some(selected)));
            t += 10;
        }
        fired
    }

    #[test]
    fn a_sustained_hold_fires_exactly_once() {
        let t0 = Instant::now();
        let mut h = Hold::new(t0);
        // Held for three seconds: one forget, not several.
        assert_eq!(hold(&mut h, t0, 3000, A), vec![A.to_string()]);
    }

    #[test]
    fn a_tap_never_fires_even_if_the_release_is_lost() {
        let t0 = Instant::now();
        let mut h = Hold::new(t0);
        h.press(t0, Some(A.to_string()));
        // No release event, no repeats: tick well past HOLD.
        for t in (0..3000).step_by(10) {
            assert_eq!(h.tick(t0 + ms(t), Some(A)), None, "fired at {t} ms");
        }
        assert!(h.progress(t0 + ms(3000)).is_none());
    }

    #[test]
    fn releasing_early_cancels() {
        let t0 = Instant::now();
        let mut h = Hold::new(t0);
        h.press(t0, Some(A.to_string()));
        h.press(t0 + ms(500), Some(A.to_string()));
        h.release();
        assert_eq!(h.tick(t0 + ms(700), Some(A)), None);
        assert!(h.progress(t0 + ms(700)).is_none());
    }

    #[test]
    fn selection_change_cancels_and_stays_cancelled_while_held() {
        let t0 = Instant::now();
        let mut h = Hold::new(t0);
        h.press(t0, Some(A.to_string()));
        h.press(t0 + ms(500), Some(A.to_string()));
        // The armed device vanished; B is selected now.
        assert_eq!(h.tick(t0 + ms(510), Some(B)), None);
        // The key is still down and repeating — it must not re-arm on B.
        for t in (520..3000).step_by(30) {
            h.press(t0 + ms(t), Some(B.to_string()));
            assert_eq!(h.tick(t0 + ms(t), Some(B)), None, "fired at {t} ms");
        }
    }

    #[test]
    fn a_new_hold_works_after_release_by_silence() {
        let t0 = Instant::now();
        let mut h = Hold::new(t0);
        assert_eq!(hold(&mut h, t0, 1500, A), vec![A.to_string()]);
        // Key let go (no events); the repeat gap clears the latch.
        let t1 = t0 + ms(2500);
        assert_eq!(h.tick(t1, Some(B)), None);
        assert_eq!(hold(&mut h, t1, 1500, B), vec![B.to_string()]);
    }
}
