use super::*;

#[test]
fn the_button_mask_tracks_numbered_buttons_until_it_runs_out_of_bits() {
    let mut mask = ButtonMask::NONE;
    assert!(mask.is_empty());
    mask.insert(PointerButton::Left);
    mask.insert(PointerButton::Other(3));
    mask.insert(PointerButton::Other(28));
    assert!(mask.contains(PointerButton::Left));
    assert!(mask.contains(PointerButton::Other(3)));
    assert!(mask.contains(PointerButton::Other(28)));
    assert!(!mask.contains(PointerButton::Right));
    assert!(!mask.is_empty());
    // Raw numbers at or above 29 have no bit: untracked, never
    // colliding with another button's bit.
    mask.insert(PointerButton::Other(29));
    assert!(!mask.contains(PointerButton::Other(29)));
}
