//! Tests for HUD keep-visible helpers in [`super`].

use super::{hud_offscreen, hud_should_restore};

#[test]
fn minimized_or_hidden_hud_is_restored_while_keep_is_on() {
    assert!(hud_should_restore(true, true, true));
    assert!(hud_should_restore(true, false, false));
    assert!(!hud_should_restore(true, false, true));
}

#[test]
fn closed_hud_is_not_pulled_back() {
    assert!(!hud_should_restore(false, true, false));
    assert!(!hud_should_restore(false, false, false));
}

#[test]
fn offscreen_hud_is_detected_against_the_virtual_screen() {
    assert!(hud_offscreen(-32000, -32000, -31840, -31972, 0, 0, 1680, 1050));
    assert!(!hud_offscreen(560, 16, 1120, 236, 0, 0, 1680, 1050));
}
