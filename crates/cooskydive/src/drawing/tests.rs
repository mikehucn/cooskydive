//! Tests for [`super`] (`drawing`).

use super::*;

// NOTE: recorder state is process-global, so the stateful checks run in
// one sequential test instead of racing each other.
#[test]
fn record_export_roundtrip_and_clear() {
    clear();
    assert!(!has_drawing());
    assert!(export_png(Path::new("unused.png")).is_err());

    // COLORREF coral: R=255 G=127 B=80.
    let coral = 255u32 | (127 << 8) | (80 << 16);
    record_stroke(&[(0, 0), (40, 0), (40, 40)], coral, 6);
    record_stroke(&[(10, 10)], coral, 6); // single point: ignored
    assert!(has_drawing());

    let path = std::env::temp_dir().join(format!(
        "coosky-drawing-test-{}.png",
        std::process::id()
    ));
    export_png(&path).expect("export should succeed");
    let bytes = std::fs::read(&path).expect("png readable");
    let _ = std::fs::remove_file(&path);
    assert_eq!(&bytes[0..8], &[137, 80, 78, 71, 13, 10, 26, 10]);
    let w = u32::from_be_bytes(bytes[16..20].try_into().unwrap());
    let h = u32::from_be_bytes(bytes[20..24].try_into().unwrap());
    // bbox: pts 0..40 expanded by width/2=3 and export pad 16 on every side: 40+2*(3+16)+1 = 79.
    assert_eq!((w, h), (79, 79));

    clear();
    assert!(!has_drawing());
}

#[test]
fn bbox_expands_by_brush_width() {
    let ops = vec![
        StrokeOp {
            pts: vec![(100, 100), (200, 50)],
            rgb: [255, 127, 80],
            width: 10,
        },
        StrokeOp {
            pts: vec![(150, 300)],
            rgb: [26, 26, 26],
            width: 2,
        },
    ];
    assert_eq!(ops_bbox(&ops), Some((95, 45, 205, 301)));
    assert_eq!(ops_bbox(&[]), None);
}
