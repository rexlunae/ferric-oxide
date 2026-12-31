//! Translate timeslice selection into a physical context handoff.
//!
//! A scheme handler can run on a client's timeslice. Retaining that timeslice
//! still requires switching back to the client when the handler parks. Carry
//! the selected guard through this decision so a wakeup cannot invalidate it.

#![forbid(unsafe_code)]

/// A scheduler decision, with ownership of the selected context guards.
pub(crate) enum Scheduled<C, A> {
    /// Keep the current timeslice owner, which may differ from the running context.
    Retained(C),
    /// Assign the timeslice to a new owner and retain its address-space guard.
    Replaced {
        previous: C,
        next: C,
        address_space: A,
    },
}

/// The physical handoff required by a scheduler decision.
pub(crate) enum Handoff<C, A> {
    /// Both the timeslice owner and the running context stay the same.
    RetainedCurrent,
    /// The new timeslice owner is already running after a direct switch.
    SelectedCurrent,
    /// Switch to the owner, retaining any guards obtained during selection.
    Switch {
        previous: Option<C>,
        next: C,
        /// Absent for a retained owner; its address space has not been acquired yet.
        address_space: Option<A>,
    },
}

/// The scheduler's next action after resolving a selection against the
/// physically running context.
pub(crate) enum ResolvedHandoff<C, A> {
    /// No physical switch: the selected owner is the running, non-idle context.
    Continue,
    /// No physical switch: the running context is the actual idle context and
    /// no context is ready.
    Idle,
    /// No physical switch: the idle context passed over a runnable context that
    /// was locked elsewhere.
    Contended,
    /// Switch to `next`, retaining any guards required by the handoff.
    Switch {
        previous: Option<C>,
        next: C,
        address_space: Option<A>,
    },
}

impl<C, A> Scheduled<C, A> {
    /// Determines whether the selected owner is already the physical context.
    pub(crate) fn handoff(self, is_current: impl FnOnce(&C) -> bool) -> Handoff<C, A> {
        match self {
            Self::Retained(next) => {
                if is_current(&next) {
                    Handoff::RetainedCurrent
                } else {
                    Handoff::Switch {
                        previous: None,
                        next,
                        address_space: None,
                    }
                }
            }
            Self::Replaced {
                previous,
                next,
                address_space,
            } => {
                if is_current(&next) {
                    Handoff::SelectedCurrent
                } else {
                    Handoff::Switch {
                        previous: Some(previous),
                        next,
                        address_space: Some(address_space),
                    }
                }
            }
        }
    }

    /// Resolves the selection against the running context. Only the actual idle
    /// context may report [`ResolvedHandoff::Idle`] or
    /// [`ResolvedHandoff::Contended`]; retaining a running non-idle owner
    /// continues it, and a retained owner that differs from the running context
    /// is restored with a physical switch.
    pub(crate) fn resolve(
        self,
        is_current: impl FnOnce(&C) -> bool,
        current_is_idle: bool,
        passed_over: bool,
    ) -> ResolvedHandoff<C, A> {
        match self.handoff(is_current) {
            Handoff::RetainedCurrent if current_is_idle => {
                if passed_over {
                    ResolvedHandoff::Contended
                } else {
                    ResolvedHandoff::Idle
                }
            }
            Handoff::RetainedCurrent | Handoff::SelectedCurrent => ResolvedHandoff::Continue,
            Handoff::Switch {
                previous,
                next,
                address_space,
            } => ResolvedHandoff::Switch {
                previous,
                next,
                address_space,
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{Handoff, ResolvedHandoff, Scheduled};
    use core::cell::Cell;
    use std::rc::Rc;

    struct GuardedOwner {
        id: u8,
        drops: Rc<Cell<usize>>,
    }

    impl GuardedOwner {
        fn new(id: u8, drops: &Rc<Cell<usize>>) -> Self {
            Self {
                id,
                drops: Rc::clone(drops),
            }
        }
    }

    impl Drop for GuardedOwner {
        fn drop(&mut self) {
            self.drops.set(self.drops.get() + 1);
        }
    }

    #[test]
    fn a_client_woken_after_the_direct_switch_check_reclaims_its_timeslice() {
        let client_runnable = Rc::new(Cell::new(false));
        let handler_runnable = Rc::new(Cell::new(false));
        // The first direct-switch check cannot resume the blocked client.
        assert!(!client_runnable.get());
        // A worker answers while the scheduler is selecting its next owner.
        client_runnable.set(true);
        let selection: Scheduled<_, ()> = Scheduled::Retained(Rc::clone(&client_runnable));
        let Handoff::Switch {
            previous,
            next,
            address_space,
        } = selection.handoff(|owner| Rc::ptr_eq(owner, &handler_runnable))
        else {
            panic!("retaining the client's timeslice must not resume the blocked handler");
        };
        assert!(Rc::ptr_eq(&next, &client_runnable));
        assert!(next.get());
        assert!(!handler_runnable.get());
        assert!(previous.is_none());
        assert!(address_space.is_none());
    }

    #[test]
    fn retaining_the_running_owner_needs_no_physical_switch() {
        let selection: Scheduled<_, ()> = Scheduled::Retained(7);
        assert!(matches!(
            selection.handoff(|owner| *owner == 7),
            Handoff::RetainedCurrent
        ));
    }

    #[test]
    fn a_directly_running_handler_can_become_the_new_timeslice_owner() {
        assert!(matches!(
            Scheduled::Replaced {
                previous: 7,
                next: 9,
                address_space: (),
            }
            .handoff(|owner| *owner == 9),
            Handoff::SelectedCurrent
        ));
    }

    #[test]
    fn changing_to_a_nonrunning_owner_preserves_both_guards_and_its_address_space() {
        let Handoff::Switch {
            previous,
            next,
            address_space,
        } = (Scheduled::Replaced {
            previous: 7,
            next: 9,
            address_space: 13,
        })
        .handoff(|owner| *owner == 7)
        else {
            panic!("new owner requires a switch");
        };
        assert_eq!(previous, Some(7));
        assert_eq!(next, 9);
        assert_eq!(address_space, Some(13));
    }

    #[test]
    fn a_late_client_wake_keeps_the_guard_and_switches_from_the_parked_handler() {
        let drops = Rc::new(Cell::new(0));
        let client = GuardedOwner::new(1, &drops);
        let handler_id = 2;
        let selection: Scheduled<GuardedOwner, ()> = Scheduled::Retained(client);
        let decision = selection.resolve(|owner| owner.id == handler_id, false, false);
        let ResolvedHandoff::Switch {
            previous,
            next,
            address_space,
        } = decision
        else {
            panic!("a retained client differing from the running handler needs a switch");
        };
        assert!(previous.is_none());
        assert_eq!(next.id, 1);
        assert!(address_space.is_none());
        assert_eq!(
            drops.get(),
            0,
            "the retained owner guard stays locked through the handoff decision"
        );
        drop(next);
        assert_eq!(drops.get(), 1);
    }

    #[test]
    fn a_retained_running_owner_continues_without_reporting_idleness() {
        let selection: Scheduled<_, ()> = Scheduled::Retained(7);
        assert!(matches!(
            selection.resolve(|owner| *owner == 7, false, true),
            ResolvedHandoff::Continue
        ));
    }

    #[test]
    fn only_the_idle_context_reports_idle_or_contended() {
        let idle: Scheduled<_, ()> = Scheduled::Retained(7);
        assert!(matches!(
            idle.resolve(|owner| *owner == 7, true, false),
            ResolvedHandoff::Idle
        ));
        let contended: Scheduled<_, ()> = Scheduled::Retained(7);
        assert!(matches!(
            contended.resolve(|owner| *owner == 7, true, true),
            ResolvedHandoff::Contended
        ));
    }

    #[test]
    fn a_replaced_selection_switches_and_keeps_both_guards() {
        let selection: Scheduled<_, _> = Scheduled::Replaced {
            previous: 7,
            next: 9,
            address_space: 13,
        };
        let ResolvedHandoff::Switch {
            previous,
            next,
            address_space,
        } = selection.resolve(|owner| *owner == 7, false, false)
        else {
            panic!("a replacement owner differing from the running context needs a switch");
        };
        assert_eq!(previous, Some(7));
        assert_eq!(next, 9);
        assert_eq!(address_space, Some(13));
    }

    #[test]
    fn a_replaced_selection_for_the_running_context_continues() {
        let selection: Scheduled<_, ()> = Scheduled::Replaced {
            previous: 7,
            next: 9,
            address_space: (),
        };
        assert!(matches!(
            selection.resolve(|owner| *owner == 9, false, false),
            ResolvedHandoff::Continue
        ));
    }
}
