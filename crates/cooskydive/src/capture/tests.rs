//! Tests for [`super`] (`capture`).

use super::*;

#[test]
fn bgra_to_rgb_swaps_blue_and_red() {
    let bgra = [10u8, 20, 30, 255, 1, 2, 3, 255];
    let rgb = bgra_to_rgb(&bgra, 2, 1);
    assert_eq!(rgb.get_pixel(0, 0).0, [30, 20, 10]);
    assert_eq!(rgb.get_pixel(1, 0).0, [3, 2, 1]);
}

#[test]
fn downscale_matches_original_long_edge_size() {
    let rgb = image::RgbImage::from_pixel(1680, 1050, image::Rgb([8, 16, 24]));
    let (w, h, jpeg) = downscale_jpeg(&rgb, 1470, 65);
    assert_eq!((w, h), (1470, 919));
    assert!(jpeg.starts_with(&[0xFF, 0xD8]));
}

#[test]
fn downscale_keeps_frame_already_within_max_edge() {
    let rgb = image::RgbImage::from_pixel(800, 600, image::Rgb([1, 2, 3]));
    let (w, h, jpeg) = downscale_jpeg(&rgb, 1470, 65);
    assert_eq!((w, h), (800, 600));
    assert!(!jpeg.is_empty());
}

#[test]
fn downscale_does_not_key_off_a_business_label() {
    // 负例：画面内容里的业务词不改变缩放尺寸。
    let mut rgb = image::RgbImage::from_pixel(1680, 1050, image::Rgb([0, 0, 0]));
    rgb.put_pixel(10, 10, image::Rgb([255, 255, 255]));
    let (w, h, _) = downscale_jpeg(&rgb, 1470, 65);
    assert_eq!((w, h), (1470, 919));
}
