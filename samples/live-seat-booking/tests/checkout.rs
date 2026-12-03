use last_seat::{Bookings, Effect, Event, Order, Status};

const STATUSES: [Status; 6] = [
    Status::New,
    Status::Held,
    Status::Expired,
    Status::Confirmed,
    Status::RefundPending,
    Status::Refunded,
];

const EVENTS: [Event; 4] = [
    Event::Hold,
    Event::Expire,
    Event::Paid,
    Event::RefundSettled,
];

#[test]
fn reachable_states_from_empty() {
    let mut reached = vec![Bookings::EMPTY];
    let mut next = 0;
    while next < reached.len() {
        let current = reached[next];
        next += 1;
        for order in [Order::A, Order::B] {
            for event in EVENTS {
                let mut after = current;
                after.apply(order, event);
                if !reached.contains(&after) {
                    reached.push(after);
                }
            }
        }
    }
    assert_eq!(reached.len(), 32);
    for a in [Status::Held, Status::Confirmed] {
        for b in [Status::Held, Status::Confirmed] {
            assert!(!reached.contains(&Bookings([a, b])));
        }
    }
}

#[test]
fn late_payment_preserves_the_other_buyers_hold() {
    let mut bookings = Bookings::EMPTY;
    for (order, event) in [
        (Order::A, Event::Hold),
        (Order::A, Event::Expire),
        (Order::B, Event::Hold),
    ] {
        assert_eq!(bookings.apply(order, event), Effect::None);
    }
    assert_eq!(bookings.apply(Order::A, Event::Paid), Effect::QueueRefund);
    assert_eq!(bookings, Bookings([Status::RefundPending, Status::Held]));
    assert_eq!(bookings.apply(Order::B, Event::Paid), Effect::None);
    assert_eq!(bookings.status(Order::B), Status::Confirmed);
}

#[test]
fn reachable_refund_wait_has_a_repeatable_loop_and_an_exit() {
    let mut bookings = Bookings::EMPTY;
    bookings.apply(Order::A, Event::Hold);
    bookings.apply(Order::A, Event::Expire);
    assert_eq!(bookings.apply(Order::A, Event::Paid), Effect::QueueRefund);
    let waiting = bookings;
    assert_eq!(waiting, Bookings([Status::RefundPending, Status::New]));

    assert_eq!(bookings.apply(Order::A, Event::Paid), Effect::None);
    assert_eq!(bookings, waiting);

    assert_eq!(bookings.apply(Order::A, Event::RefundSettled), Effect::None);
    assert_eq!(bookings, Bookings([Status::Refunded, Status::New]));
}

#[test]
fn every_valid_state_preserves_one_seat() {
    let occupies = |s| matches!(s, Status::Held | Status::Confirmed);
    let mut checked = 0;
    for a in STATUSES {
        for b in STATUSES {
            if occupies(a) && occupies(b) {
                continue;
            }
            for order in [Order::A, Order::B] {
                for event in EVENTS {
                    let mut bookings = Bookings([a, b]);
                    bookings.apply(order, event);
                    assert!(!(occupies(bookings.0[0]) && occupies(bookings.0[1])));
                    checked += 1;
                }
            }
        }
    }
    assert_eq!(checked, 256);
}
