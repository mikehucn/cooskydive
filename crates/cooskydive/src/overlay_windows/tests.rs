//! Tests for [`super`] (`overlay_windows`).

use super::*;

#[test]
fn cursor_badge_is_the_two_letters_ai() {
    assert_eq!(CURSOR_BADGE, "AI");
    assert_eq!(CURSOR_BADGE.chars().count(), 2);
}

#[test]
fn cursor_badge_is_not_a_business_phrase() {
    assert_ne!(CURSOR_BADGE, "画图");
    assert!(!CURSOR_BADGE.contains("Paint"));
}
