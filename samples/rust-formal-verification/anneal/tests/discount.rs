use anneal_discount_verification::is_valid_discount;

#[test]
fn accepts_free_orders_but_rejects_discounts_over_the_price() {
    assert!(is_valid_discount(0));
    assert!(is_valid_discount(100));
    assert!(!is_valid_discount(101));
    assert!(!is_valid_discount(u8::MAX));
}

#[test]
fn checks_every_percentage_against_the_amount_left_on_a_100_yen_order() {
    for rate in 0..=u8::MAX {
        let remaining_yen = 100 - i16::from(rate);
        assert_eq!(is_valid_discount(rate), remaining_yen >= 0, "rate = {rate}");
    }
}
