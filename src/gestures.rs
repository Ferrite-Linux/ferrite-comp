//! Trackpad gestures. Three or four fingers belong to the desktop:
//! sideways moves to the next or previous workspace (fingers to the left
//! bring in the workspace on the right, as on a Mac), up opens the
//! overview, down closes it.
//! Everything else (two-finger pinch, for zooming in Firefox or Images, and
//! any gesture while the screen is locked) goes to the app under the
//! pointer through the pointer-gestures protocol.

use smithay::backend::input::{
    Event, GestureBeginEvent, GestureEndEvent, GesturePinchUpdateEvent as _,
    GestureSwipeUpdateEvent as _, InputBackend,
};
use smithay::input::pointer::{
    GestureHoldBeginEvent, GestureHoldEndEvent, GesturePinchBeginEvent, GesturePinchEndEvent,
    GesturePinchUpdateEvent, GestureSwipeBeginEvent, GestureSwipeEndEvent, GestureSwipeUpdateEvent,
};
use smithay::utils::SERIAL_COUNTER;

use crate::state::Ferrite;

/// How far the fingers travel (in libinput's units, about a pixel each)
/// before a swipe counts.
const DISTANCE: f64 = 120.0;

/// A three- or four-finger swipe the desktop is following.
#[derive(Default)]
pub struct Swipe {
    dx: f64,
    dy: f64,
}

/// What a finished desktop swipe does.
#[derive(Debug, PartialEq, Eq)]
pub enum SwipeAction {
    /// Content moves with the fingers: fingers to the left show the
    /// workspace on the right.
    NextWorkspace,
    PrevWorkspace,
    Overview,
    CloseOverview,
    Nothing,
}

pub fn swipe_action(dx: f64, dy: f64) -> SwipeAction {
    if dx.abs() < DISTANCE && dy.abs() < DISTANCE {
        return SwipeAction::Nothing;
    }
    if dx.abs() > dy.abs() {
        if dx < 0.0 {
            SwipeAction::NextWorkspace
        } else {
            SwipeAction::PrevWorkspace
        }
    } else if dy < 0.0 {
        SwipeAction::Overview
    } else {
        SwipeAction::CloseOverview
    }
}

impl Ferrite {
    fn desktop_swipe(&self, fingers: u32) -> bool {
        fingers >= 3 && !self.locked()
    }

    pub fn on_swipe_begin<B: InputBackend>(&mut self, e: B::GestureSwipeBeginEvent) {
        if self.desktop_swipe(e.fingers()) {
            self.swipe = Some(Swipe::default());
            return;
        }
        let pointer = self.seat.get_pointer().unwrap();
        pointer.gesture_swipe_begin(
            self,
            &GestureSwipeBeginEvent {
                serial: SERIAL_COUNTER.next_serial(),
                time: e.time_msec(),
                fingers: e.fingers(),
            },
        );
    }

    pub fn on_swipe_update<B: InputBackend>(&mut self, e: B::GestureSwipeUpdateEvent) {
        if let Some(s) = self.swipe.as_mut() {
            s.dx += e.delta_x();
            s.dy += e.delta_y();
            return;
        }
        let pointer = self.seat.get_pointer().unwrap();
        pointer.gesture_swipe_update(
            self,
            &GestureSwipeUpdateEvent {
                time: e.time_msec(),
                delta: e.delta(),
            },
        );
    }

    pub fn on_swipe_end<B: InputBackend>(&mut self, e: B::GestureSwipeEndEvent) {
        if let Some(s) = self.swipe.take() {
            if e.cancelled() {
                return;
            }
            match swipe_action(s.dx, s.dy) {
                SwipeAction::NextWorkspace => self.switch_workspace(self.workspace + 1),
                SwipeAction::PrevWorkspace => {
                    if self.workspace > 0 {
                        self.switch_workspace(self.workspace - 1);
                    }
                }
                SwipeAction::Overview => {
                    if self.overview.is_none() {
                        self.toggle_overview();
                    }
                }
                SwipeAction::CloseOverview => self.close_overview(),
                SwipeAction::Nothing => {}
            }
            self.needs_redraw = true;
            return;
        }
        let pointer = self.seat.get_pointer().unwrap();
        pointer.gesture_swipe_end(
            self,
            &GestureSwipeEndEvent {
                serial: SERIAL_COUNTER.next_serial(),
                time: e.time_msec(),
                cancelled: e.cancelled(),
            },
        );
    }

    pub fn on_pinch_begin<B: InputBackend>(&mut self, e: B::GesturePinchBeginEvent) {
        let pointer = self.seat.get_pointer().unwrap();
        pointer.gesture_pinch_begin(
            self,
            &GesturePinchBeginEvent {
                serial: SERIAL_COUNTER.next_serial(),
                time: e.time_msec(),
                fingers: e.fingers(),
            },
        );
    }

    pub fn on_pinch_update<B: InputBackend>(&mut self, e: B::GesturePinchUpdateEvent) {
        let pointer = self.seat.get_pointer().unwrap();
        pointer.gesture_pinch_update(
            self,
            &GesturePinchUpdateEvent {
                time: e.time_msec(),
                delta: e.delta(),
                scale: e.scale(),
                rotation: e.rotation(),
            },
        );
    }

    pub fn on_pinch_end<B: InputBackend>(&mut self, e: B::GesturePinchEndEvent) {
        let pointer = self.seat.get_pointer().unwrap();
        pointer.gesture_pinch_end(
            self,
            &GesturePinchEndEvent {
                serial: SERIAL_COUNTER.next_serial(),
                time: e.time_msec(),
                cancelled: e.cancelled(),
            },
        );
    }

    pub fn on_hold_begin<B: InputBackend>(&mut self, e: B::GestureHoldBeginEvent) {
        let pointer = self.seat.get_pointer().unwrap();
        pointer.gesture_hold_begin(
            self,
            &GestureHoldBeginEvent {
                serial: SERIAL_COUNTER.next_serial(),
                time: e.time_msec(),
                fingers: e.fingers(),
            },
        );
    }

    pub fn on_hold_end<B: InputBackend>(&mut self, e: B::GestureHoldEndEvent) {
        let pointer = self.seat.get_pointer().unwrap();
        pointer.gesture_hold_end(
            self,
            &GestureHoldEndEvent {
                serial: SERIAL_COUNTER.next_serial(),
                time: e.time_msec(),
                cancelled: e.cancelled(),
            },
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn directions() {
        assert_eq!(swipe_action(-300.0, 20.0), SwipeAction::NextWorkspace);
        assert_eq!(swipe_action(300.0, -20.0), SwipeAction::PrevWorkspace);
        assert_eq!(swipe_action(10.0, -200.0), SwipeAction::Overview);
        assert_eq!(swipe_action(10.0, 200.0), SwipeAction::CloseOverview);
        assert_eq!(swipe_action(50.0, 40.0), SwipeAction::Nothing);
    }
}
