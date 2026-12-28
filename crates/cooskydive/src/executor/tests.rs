//! Tests for [`super`] (`executor`).

use super::*;

#[test]
fn stroke_interp_two_close_points_subdivided() {
    // 两点路径退化为直线细分：端点不变，中间至少一个内插点。
    let pts = interpolated_stroke_points(&[0, 0, 3, 4]);
    assert_eq!(pts.first(), Some(&(0, 0)));
    assert_eq!(pts.last(), Some(&(3, 4)));
    assert!(pts.len() >= 3);
}

#[test]
fn stroke_interp_long_segment_subdivided() {
    // 两点路径按 dist/8 步进（上游镜像）：60 单位 → 7 步、共 8 点，间距 8~9。
    let pts = interpolated_stroke_points(&[0, 0, 60, 0]);
    assert_eq!(pts.len(), 8);
    assert_eq!(pts.first(), Some(&(0, 0)));
    assert_eq!(pts.last(), Some(&(60, 0)));
    assert!(pts.windows(2).all(|w| (8..=9).contains(&(w[1].0 - w[0].0))));
}

#[test]
fn stroke_interp_preserves_multi_waypoints() {
    let pts = interpolated_stroke_points(&[100, 100, 100, 160, 160, 160]);
    assert_eq!(pts.first(), Some(&(100, 100)));
    assert_eq!(pts.last(), Some(&(160, 160)));
    // 样条必过每个 waypoint（精确命中，非近似）。
    assert!(pts.contains(&(100, 160)));
    // 拐角处样条在两侧外鼓（CR 过冲，与上游一致，区别于贴边折线）：
    // 第一段存在 x<100 的点、第二段存在 y>160 的点。
    assert!(pts.iter().any(|&(x, y)| x < 100 && y > 100 && y < 160));
    assert!(pts.iter().any(|&(x, y)| y > 160 && x > 100 && x < 160));
}

#[test]
fn stroke_interp_closed_loop_wraps() {
    // 首尾相接的闭环：绕回包围，不在结尾处折返造尖刺；waypoint 全保留。
    let pts = interpolated_stroke_points(&[0, 0, 100, 0, 100, 100, 0, 100, 0, 0]);
    assert_eq!(pts.first(), Some(&(0, 0)));
    assert_eq!(pts.last(), Some(&(0, 0)));
    for wp in [(100, 0), (100, 100), (0, 100)] {
        assert!(pts.contains(&wp));
    }
}

#[test]
fn ellipse_path_points_rotate_and_clamp_segments() {
    let f = sent_frame();
    // 未旋转：宽 > 高；旋转 90°（度）后：高 > 宽（长短轴互换）。
    let flat = ellipse_path_points(&f, 735, 460, 200, 100, 0, 36, false);
    let span = |pts: &[(i32, i32)]| -> (i32, i32) {
        (
            pts.iter().map(|p| p.0).max().unwrap() - pts.iter().map(|p| p.0).min().unwrap(),
            pts.iter().map(|p| p.1).max().unwrap() - pts.iter().map(|p| p.1).min().unwrap(),
        )
    };
    let (fw, fh) = span(&flat);
    assert!(fw > fh);
    let upright = ellipse_path_points(&f, 735, 460, 200, 100, 90, 36, false);
    let (uw, uh) = span(&upright);
    assert!(uh > uw);
    // 段数钳制 16..=256（动画大圆需要更高段数防折线感）：超界时点数 = 钳制值 + 1（闭环含首尾）。
    assert_eq!(ellipse_path_points(&f, 735, 460, 200, 100, 0, 999, false).len(), 257);
    assert_eq!(ellipse_path_points(&f, 735, 460, 200, 100, 0, 1, false).len(), 17);
    // 闭环：首尾重合。
    assert_eq!(flat.first(), flat.last());
}

#[test]
fn poly_band_intervals_cover_square_middle_and_miss_outside() {
    let sq = [(0, 0), (100, 0), (100, 100), (0, 100)];
    assert_eq!(poly_band_intervals(&sq, 50.0), vec![(0, 100)]);
    // 负例：行在多边形之外时不产生填充带。
    assert!(poly_band_intervals(&sq, 150.0).is_empty());
    assert!(poly_band_intervals(&sq, -5.0).is_empty());
}

fn sent_frame() -> ScreenFrame {
    ScreenFrame {
        seq: 0,
        width: 1470,
        height: 919,
        orig_width: 1920,
        orig_height: 1200,
        display_origin: (0, 0),
        display_index: 0,
        jpeg: Vec::new(),
        ts_str: String::new(),
    }
}

#[test]
fn map_pixel_endpoints_land_on_last_physical_pixel() {
    let f = sent_frame();
    assert_eq!(map_to_screen(&f, 0, 0, false, 1.0), (0, 0));
    assert_eq!(map_to_screen(&f, 1469, 918, false, 1.0), (1919, 1199));
    // 超界钳制到最后一像素，不落到屏外。
    assert_eq!(map_to_screen(&f, 9999, 9999, false, 1.0), (1919, 1199));
    assert_eq!(map_to_screen(&f, -5, -5, false, 1.0), (0, 0));
}

#[test]
fn map_normalized_1000_lands_on_last_pixel_and_origin_offsets() {
    let mut f = sent_frame();
    assert_eq!(map_to_screen(&f, 1000, 1000, true, 1.0), (1919, 1199));
    assert_eq!(map_to_screen(&f, 0, 0, true, 1.0), (0, 0));
    f.display_origin = (1920, 0);
    assert_eq!(map_to_screen(&f, 1469, 918, false, 1.0), (3839, 1199));
}

#[test]
fn app_name_guard_rejects_shell_metacharacters_only() {
    assert!(app_name_unsafe("a&b"));
    assert!(app_name_unsafe("a|b"));
    assert!(app_name_unsafe("a;b"));
    assert!(app_name_unsafe("%PATH%"));
    assert!(app_name_unsafe("a\nb"));
    // 负例：带空格与中文的应用名是正常指令，不拦截。
    assert!(!app_name_unsafe("Visual Studio Code"));
    assert!(!app_name_unsafe("记事本"));
}

#[test]
fn sid_last_rid_parses_integrity_sids() {
    // S-1-16-4096 (low) / S-1-16-12288 (high): revision 1, count 1, authority 5.
    let low = [1u8, 1, 0, 0, 0, 0, 0, 5, 0x00, 0x10, 0, 0];
    let high = [1u8, 1, 0, 0, 0, 0, 0, 5, 0x00, 0x30, 0, 0];
    assert_eq!(sid_last_rid(&low), Some(4096));
    assert_eq!(sid_last_rid(&high), Some(12288));
    assert_eq!(sid_last_rid(&[1, 0, 0]), None);
}

#[test]
fn dry_run_executor_simulates_without_touching_input() {
    let exec = DryRunExecutor;
    let cmd = ActionCommand {
        verb: "click".to_string(),
        args: serde_json::json!({"x": 1, "y": 2}),
        raw: "click 1 2".to_string(),
    };
    let frame = sent_frame();
    let result = exec.execute(&cmd, &frame);
    assert!(result.ok && result.simulated);
    // 普通执行器路径的 simulated 恒为 false（默认构造器口径）。
    assert!(!ActionResult::ok(&cmd).simulated);
}

#[test]
fn uri_detection_excludes_drive_paths() {
    assert!(looks_like_uri("ms-settings:"));
    assert!(looks_like_uri("https://example.com"));
    assert!(!looks_like_uri("C:\\Apps\\foo.exe"));
    assert!(!looks_like_uri("C:/Apps/foo.exe"));
    assert!(!looks_like_uri("记事本"));
    assert!(!looks_like_uri("1abc:foo"));
    assert!(is_drive_path("C:\\Apps\\foo.exe"));
    assert!(!is_drive_path("ms-settings:"));
}

#[test]
fn alias_groups_resolve_colloquial_and_bilingual_names() {
    // 口语名「微软浏览器」应解析到 msedge 执行别名与显示名候选。
    let g = app_alias_group("微软浏览器").expect("edge alias group");
    assert_eq!(g.exe, Some("msedge"));
    assert!(app_candidate_names("微软浏览器").iter().any(|n| n == "Microsoft Edge"));
    assert_eq!(app_alias_group("edge").and_then(|g| g.exe), Some("msedge"));
    assert_eq!(app_alias_group("Microsoft Edge").and_then(|g| g.exe), Some("msedge"));
    // 流式识别把 EDGE 听成「爱几」的常见汉字化叫法同样直达。
    assert_eq!(app_alias_group("爱几浏览器").and_then(|g| g.exe), Some("msedge"));
    assert_eq!(app_alias_group("爱几").and_then(|g| g.exe), Some("msedge"));
    assert_eq!(app_alias_group("谷歌浏览器").and_then(|g| g.exe), Some("chrome"));
    assert_eq!(app_alias_group("火狐").and_then(|g| g.exe), Some("firefox"));
    assert_eq!(app_alias_group("截图工具").and_then(|g| g.exe), Some("SnippingTool"));
    assert_eq!(app_alias_group("任务管理器").and_then(|g| g.exe), Some("taskmgr"));
    // 原有九组行为不变。
    assert_eq!(app_alias_group("记事本").and_then(|g| g.exe), Some("notepad"));
    assert_eq!(app_alias_group("画图").and_then(|g| g.exe), Some("mspaint"));
    assert_eq!(app_alias_group("word").and_then(|g| g.exe), Some("winword"));
}

#[test]
fn alias_candidates_keep_raw_name_first_and_skip_unknown_words() {
    // 负例：任意业务词不获得别名，候选集只有原名本身。
    assert_eq!(app_candidate_names("记账软件2026"), vec!["记账软件2026".to_string()]);
    assert_eq!(app_candidate_names("周报表格"), vec!["周报表格".to_string()]);
    assert_eq!(app_alias_group("项目周报工具"), None);
    // 设置类只有显示名候选、无执行别名（靠快捷方式层解析）。
    let g = app_alias_group("设置").expect("settings alias group");
    assert_eq!(g.exe, None);
    assert!(app_candidate_names("设置").iter().any(|n| n == "Settings"));
}

#[test]
fn stem_match_exact_pass_rejects_substring_hits() {
    // 裸名归一化时精确趟拒绝包含命中、包含趟放行；但候选集含全名时精确命中。
    let bare = vec![normalize_app_key("code")];
    assert!(!stem_matches("visualstudiocode", &bare, true));
    assert!(stem_matches("visualstudiocode", &bare, false));
    let norms = app_candidate_norms("code");
    assert!(stem_matches("visualstudiocode", &norms, true));
    assert!(stem_matches("code", &norms, true));
    // Edge 口语名候选应精确命中开始菜单的 Microsoft Edge 文件名干。
    let edge_norms = app_candidate_norms("微软浏览器");
    assert!(stem_matches("microsoftedge", &edge_norms, true));
    assert!(!stem_matches("microsoftedge", &["微软浏览器".to_string()], true));
}

#[test]
fn overlay_ttl_defaults_and_caps_upstream_style() {
    let cmd = |args: serde_json::Value| ActionCommand {
        verb: "pen".to_string(),
        args,
        raw: String::new(),
    };
    // 缺省与非正值 → 默认 10s；显式值尊重但上限 20s。
    assert_eq!(overlay_ttl_ms(&cmd(serde_json::json!({}))), 10_000);
    assert_eq!(overlay_ttl_ms(&cmd(serde_json::json!({"ttl": 0}))), 10_000);
    assert_eq!(overlay_ttl_ms(&cmd(serde_json::json!({"ttl": -5}))), 10_000);
    assert_eq!(overlay_ttl_ms(&cmd(serde_json::json!({"ttl": 3000}))), 3000);
    assert_eq!(overlay_ttl_ms(&cmd(serde_json::json!({"ttl": 60_000}))), 20_000);
}
