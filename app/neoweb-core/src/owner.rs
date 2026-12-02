// SPDX-License-Identifier: Apache-2.0
//! The order of D4's owner work (docs neoui-shell/protocol.md "Owner work"): the shell wakes each ticket **once**
//! (`jobs::wakes` marks it dispatched), so a ticket woken while another is worked on waits here instead of being
//! dropped (it would time out). NEOWEB works on one ticket at a time, from its claim until its report is taken.

use alloc::collections::VecDeque;

#[derive(Debug, Default)]
pub struct Jobs {
    queued: VecDeque<u32>,
    /// The ticket being worked on: claimed (or being claimed), its report not taken yet.
    current: Option<u32>,
    /// Owner work came in this run.
    worked: bool,
    /// The user saw the browser this run: it never quits for being done then.
    pub shown: bool,
}

impl Jobs {
    /// `AppEvent::OwnerWork` / `AppEvent::ClearTicket`: kept until [`Jobs::take`] gives it (once).
    pub fn woken(&mut self, ticket: u32) {
        self.worked = true;
        if self.current != Some(ticket) && !self.queued.contains(&ticket) {
            self.queued.push_back(ticket);
        }
    }

    /// The next ticket to claim (it is then the one worked on), when none is being worked on.
    pub fn take(&mut self) -> Option<u32> {
        if self.current.is_some() {
            return None;
        }
        self.current = self.queued.pop_front();
        self.current
    }

    /// `ticket`'s claim failed for now: it is claimed again first, on the next try.
    pub fn later(&mut self, ticket: u32) {
        if self.current == Some(ticket) {
            self.current = None;
            self.queued.push_front(ticket);
        }
    }

    /// `ticket` is over: its report taken (or given up), or its claim refused for good.
    pub fn ended(&mut self, ticket: u32) {
        if self.current == Some(ticket) {
            self.current = None;
        }
    }

    /// A ticket waits for its claim (the event loop wakes for it).
    pub fn waiting(&self) -> bool {
        !self.queued.is_empty()
    }

    /// Started only for owner work, never shown, and all of it over: NEOWEB quits.
    pub fn done(&self) -> bool {
        self.worked && !self.shown && self.current.is_none() && self.queued.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_ticket_woken_while_busy_waits_its_turn() {
        let mut j = Jobs::default();
        j.woken(1);
        assert_eq!(j.take(), Some(1));
        j.woken(2); // Settings measures again while the clear runs
        assert_eq!(j.take(), None, "one at a time");
        assert!(j.waiting());
        j.ended(1);
        assert_eq!(j.take(), Some(2));
        j.ended(2);
        assert_eq!(j.take(), None);
        assert!(j.done());
    }

    #[test]
    fn a_repeated_wake_is_one_job() {
        let mut j = Jobs::default();
        j.woken(1);
        j.woken(1);
        assert_eq!(j.take(), Some(1));
        j.woken(1); // the one being worked on
        j.ended(1);
        assert_eq!(j.take(), None);
    }

    #[test]
    fn a_claim_that_failed_for_now_goes_first_again() {
        let mut j = Jobs::default();
        j.woken(1);
        j.woken(2);
        assert_eq!(j.take(), Some(1));
        j.later(1);
        assert!(!j.done());
        assert_eq!(j.take(), Some(1));
    }

    #[test]
    fn done_only_when_hidden_and_idle() {
        let mut j = Jobs::default();
        assert!(!j.done(), "no work: a normal start");
        j.woken(1);
        assert!(!j.done());
        assert_eq!(j.take(), Some(1));
        assert!(!j.done(), "its report isn't taken yet");
        j.ended(1);
        assert!(j.done());
        j.shown = true;
        assert!(!j.done(), "the user opened it meanwhile");
    }
}
