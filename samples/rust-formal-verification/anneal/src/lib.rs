/// Returns whether a whole-number percentage is a valid discount.
pub fn is_valid_discount(rate: u8) -> bool {
    rate <= 100
}
