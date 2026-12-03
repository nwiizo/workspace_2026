#[cfg_attr(kani, derive(kani::Arbitrary))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Status {
    New = 0,
    Held = 1,
    Expired = 2,
    Confirmed = 3,
    RefundPending = 4,
    Refunded = 5,
}

#[cfg_attr(kani, derive(kani::Arbitrary))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Order {
    A = 0,
    B = 1,
}

#[cfg_attr(kani, derive(kani::Arbitrary))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Event {
    Hold,
    Expire,
    Paid,
    RefundSettled,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Effect {
    None,
    QueueRefund,
}

#[cfg_attr(kani, derive(kani::Arbitrary))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Bookings(pub [Status; 2]);

impl Bookings {
    pub const EMPTY: Self = Self([Status::New; 2]);

    pub fn status(self, order: Order) -> Status {
        self.0[order as usize]
    }

    pub fn apply(&mut self, order: Order, event: Event) -> Effect {
        let index = order as usize;
        self.0[index] = match (self.0[index], event) {
            (Status::New, Event::Hold)
                if !self
                    .0
                    .iter()
                    .any(|s| matches!(s, Status::Held | Status::Confirmed)) =>
            {
                Status::Held
            }
            (Status::Held, Event::Expire) => Status::Expired,
            (Status::Held, Event::Paid) => Status::Confirmed,
            (Status::Expired, Event::Paid) => {
                self.0[index] = Status::RefundPending;
                return Effect::QueueRefund;
            }
            (Status::RefundPending, Event::RefundSettled) => Status::Refunded,
            _ => return Effect::None,
        };
        Effect::None
    }
}

#[cfg(kani)]
mod proofs {
    use super::*;

    fn at_most_one_seat(bookings: Bookings) -> bool {
        let occupies = |s| matches!(s, Status::Held | Status::Confirmed);
        !(occupies(bookings.0[0]) && occupies(bookings.0[1]))
    }

    // Inspect the sales rules before committing to a transition implementation.
    #[kani::proof]
    fn compatible_promises_after_late_payment() {
        let outcome: Bookings = kani::any();
        let honor_payment = outcome.status(Order::A) == Status::Confirmed;
        let keep_hold = outcome.status(Order::B) == Status::Held;
        let within_capacity = at_most_one_seat(outcome);

        kani::cover!(
            honor_payment && within_capacity,
            "confirm A within capacity"
        );
        kani::cover!(keep_hold && within_capacity, "keep B within capacity");
        kani::cover!(honor_payment && keep_hold, "honor both customers");
        kani::cover!(
            honor_payment && keep_hold && within_capacity,
            "all three promises"
        );
        kani::cover!(
            outcome.status(Order::A) == Status::RefundPending && keep_hold && within_capacity,
            "refund A and keep B within capacity"
        );
    }

    // A counterexample to this induction step need not start in a reachable state.
    #[kani::proof]
    fn no_double_confirmation_is_too_weak_for_induction() {
        let mut bookings: Bookings = kani::any();
        kani::assume(bookings.0 != [Status::Confirmed; 2]);
        bookings.apply(kani::any(), kani::any());
        assert_ne!(bookings.0, [Status::Confirmed; 2]);
    }

    #[kani::proof]
    fn preserves_capacity() {
        assert!(at_most_one_seat(Bookings::EMPTY));
        let mut bookings: Bookings = kani::any();
        kani::assume(at_most_one_seat(bookings));
        bookings.apply(kani::any(), kani::any());
        assert!(at_most_one_seat(bookings));
    }

    #[kani::proof]
    fn first_hold_gets_the_seat() {
        let mut bookings = Bookings::EMPTY;
        let buyer: Order = kani::any();
        bookings.apply(buyer, Event::Hold);
        assert_eq!(bookings.status(buyer), Status::Held);
    }

    #[kani::proof]
    fn a_held_seat_waits_for_its_own_payment_or_expiry() {
        let mut bookings: Bookings = kani::any();
        let buyer: Order = kani::any();
        kani::assume(bookings.status(buyer) == Status::Held);

        let recipient: Order = kani::any();
        let event: Event = kani::any();
        bookings.apply(recipient, event);
        let expected = match (recipient == buyer, event) {
            (true, Event::Paid) => Status::Confirmed,
            (true, Event::Expire) => Status::Expired,
            _ => Status::Held,
        };
        assert_eq!(bookings.status(buyer), expected);
    }

    // Monitor one arbitrary customer's history of refund instructions.
    // A settled refund still has a job in the ledger.
    #[kani::proof]
    fn refund_instruction_matches_order_history() {
        let has_job = |status| matches!(status, Status::RefundPending | Status::Refunded);
        let observed: Order = kani::any();
        assert!(!has_job(Bookings::EMPTY.status(observed)));

        let mut bookings: Bookings = kani::any();
        let already_queued = has_job(bookings.status(observed));
        let recipient: Order = kani::any();
        let effect = bookings.apply(recipient, kani::any());
        let new_job = recipient == observed && effect == Effect::QueueRefund;
        assert!(
            !(already_queued && new_job),
            "no second instruction for this order"
        );
        assert_eq!(
            already_queued || new_job,
            has_job(bookings.status(observed)),
            "instruction history agrees with order status"
        );
    }

    #[kani::proof]
    fn late_payment_and_retries() {
        check_paid_notification(false);
    }

    // Compare the same assertions when the premise of the refund rule is unreachable.
    #[kani::proof]
    fn late_payment_excluded_by_assumption() {
        check_paid_notification(true);
    }

    fn check_paid_notification(exclude_expired: bool) {
        let mut bookings: Bookings = kani::any();
        let order: Order = kani::any();
        let before = bookings.status(order);
        if exclude_expired {
            kani::assume(before != Status::Expired);
        }
        kani::cover!(before == Status::Expired, "late payment is in scope");
        let effect = bookings.apply(order, Event::Paid);
        if before == Status::Expired {
            assert_eq!(bookings.status(order), Status::RefundPending);
            assert_eq!(effect, Effect::QueueRefund);
        }
        let once = bookings;
        assert_eq!(bookings.apply(order, Event::Paid), Effect::None);
        assert_eq!(bookings, once);
    }

    #[kani::proof]
    fn refund_waits_for_its_completion() {
        let mut bookings: Bookings = kani::any();
        let waiting_order: Order = kani::any();
        kani::assume(bookings.status(waiting_order) == Status::RefundPending);
        let recipient: Order = kani::any();
        let event: Event = kani::any();
        bookings.apply(recipient, event);
        let expected = if recipient == waiting_order && event == Event::RefundSettled {
            Status::Refunded
        } else {
            Status::RefundPending
        };
        assert_eq!(bookings.status(waiting_order), expected);
    }

    #[kani::proof]
    #[kani::unwind(6)]
    fn reach_refund_while_other_order_holds() {
        let mut bookings = Bookings::EMPTY;
        let target = Bookings([Status::RefundPending, Status::Held]);
        for step in 1..=4 {
            bookings.apply(kani::any(), kani::any());
            if step == 3 {
                kani::cover!(bookings == target, "after three events");
            }
        }
        kani::cover!(bookings == target, "after four events");
    }

    #[kani::proof]
    fn compare_refund_effect_after_rewrite() {
        let mut original: Bookings = kani::any();
        let mut candidate = original;
        let order: Order = kani::any();
        let event: Event = kani::any();
        let original_effect = original.apply(order, event);

        // Candidate rewrite: infer the refund instruction from the updated status.
        candidate.apply(order, event);
        let candidate_effect =
            if event == Event::Paid && candidate.status(order) == Status::RefundPending {
                Effect::QueueRefund
            } else {
                Effect::None
            };

        assert_eq!(original, candidate, "same order states");
        assert_eq!(original_effect, candidate_effect, "same refund instruction");
    }

    // Candidate policy: confirm even an expired reservation when payment succeeds.
    fn candidate_after<const N: usize>() -> Bookings {
        let mut bookings = Bookings::EMPTY;
        for _ in 0..N {
            let order: Order = kani::any();
            let event: Event = kani::any();
            if event == Event::Paid && bookings.status(order) == Status::Expired {
                bookings.0[order as usize] = Status::Confirmed;
            } else {
                bookings.apply(order, event);
            }
        }
        bookings
    }

    #[kani::proof]
    #[kani::unwind(6)]
    fn candidate_four_events() {
        assert_ne!(candidate_after::<4>().0, [Status::Confirmed; 2]);
    }

    #[kani::proof]
    #[kani::unwind(6)]
    fn candidate_four_events_preserves_capacity() {
        assert!(at_most_one_seat(candidate_after::<4>()));
    }

    #[kani::proof]
    #[kani::unwind(7)]
    fn candidate_five_events() {
        assert_ne!(candidate_after::<5>().0, [Status::Confirmed; 2]);
    }
}
