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

#[test]
fn the_button_mask_removes_buttons_without_touching_the_others() {
    let mut mask = ButtonMask::NONE;
    mask.insert(PointerButton::Left);
    mask.insert(PointerButton::Right);
    mask.remove(PointerButton::Left);
    assert!(!mask.contains(PointerButton::Left));
    assert!(mask.contains(PointerButton::Right));
    // Removing an absent button is a no-op.
    mask.remove(PointerButton::Middle);
    mask.remove(PointerButton::Other(29));
    assert!(mask.contains(PointerButton::Right));
}

#[test]
fn a_text_phase_distinguishes_commit_preedit_and_cancel() {
    let commit = RenderInput::Text {
        text: "hello".to_owned(),
        composition: TextPhase::Commit,
    };
    let preedit = RenderInput::Text {
        text: "hel".to_owned(),
        composition: TextPhase::Preedit { cursor: Some(2) },
    };
    let cancel = RenderInput::Text {
        text: "hel".to_owned(),
        composition: TextPhase::Cancel,
    };
    assert_ne!(commit, preedit);
    assert_ne!(preedit, cancel);
    // A preedit without a reported cursor is still a distinct phase.
    assert_ne!(
        TextPhase::Preedit { cursor: Some(2) },
        TextPhase::Preedit { cursor: None }
    );
    assert_eq!(
        RenderInput::Text {
            text: "same".to_owned(),
            composition: TextPhase::Commit,
        },
        RenderInput::Text {
            text: "same".to_owned(),
            composition: TextPhase::Commit,
        }
    );
}
