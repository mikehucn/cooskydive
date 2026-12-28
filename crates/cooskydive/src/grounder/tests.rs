//! Tests for [`super`] (`grounder`).

use super::*;

#[test]
fn grounder_admission_requires_six_gib() {
    assert!(!grounder_admitted(None));
    assert!(!grounder_admitted(Some(5 * 1024 * 1024 * 1024)));
    assert!(grounder_admitted(Some(6 * 1024 * 1024 * 1024)));
    assert!(grounder_admitted(Some(16 * 1024 * 1024 * 1024)));
}

#[test]
fn parse_grounding_coords_extracts_and_validates() {
    assert_eq!(
        parse_grounding_coords("{\"x\": 625, \"y\": 965}"),
        Some((625.0, 965.0))
    );
    assert_eq!(
        parse_grounding_coords("```json\n{\"x\": 858.5, \"y\": 688}\n```"),
        Some((858.5, 688.0))
    );
    // 模型偶尔把数字写成字符串，同样接受。
    assert_eq!(
        parse_grounding_coords("{\"x\": \"500\", \"y\": \"965\"}"),
        Some((500.0, 965.0))
    );
    // 负例：越界、缺字段与非数字字符串都判无效，调用方回主模型。
    assert_eq!(parse_grounding_coords("{\"x\": \"east\", \"y\": 10}"), None);
    assert_eq!(parse_grounding_coords("{\"x\": 1200, \"y\": 10}"), None);
    assert_eq!(parse_grounding_coords("{\"x\": 10}"), None);
    assert_eq!(parse_grounding_coords("no coords here"), None);
}

#[test]
fn disabled_grounder_locate_fails_without_network() {
    let g = Grounder::new(GrounderConfig::default());
    assert!(!g.enabled());
    assert!(g.locate(&[], 100, 100, "anything").is_err());
}

#[test]
fn cpu_server_bin_is_not_configured() {
    // Plenty of VRAM does not make a CPU build spawnable: it could never
    // meet the 3s locate deadline, so the grounder stays disabled and the
    // main model keeps answering with coordinates.
    let mut c = GrounderConfig::default();
    c.server_bin = Some(PathBuf::from("llama-server.exe"));
    c.model_path = Some(PathBuf::from("model.gguf"));
    c.vram_bytes = Some(8 * 1024 * 1024 * 1024);
    assert!(!c.configured());
    assert!(!Grounder::new(c).enabled());
}

#[test]
fn gpu_server_bin_with_enough_vram_is_enabled() {
    let mut c = GrounderConfig::default();
    c.server_bin = Some(PathBuf::from("llama-server.exe"));
    c.model_path = Some(PathBuf::from("model.gguf"));
    c.server_is_gpu = true;
    c.vram_bytes = Some(6 * 1024 * 1024 * 1024);
    assert!(c.configured());
    assert!(Grounder::new(c).enabled());
}

#[test]
fn gpu_server_bin_without_enough_vram_stays_disabled() {
    let mut c = GrounderConfig::default();
    c.server_bin = Some(PathBuf::from("llama-server.exe"));
    c.model_path = Some(PathBuf::from("model.gguf"));
    c.server_is_gpu = true;
    c.vram_bytes = Some(4 * 1024 * 1024 * 1024);
    assert!(c.configured());
    assert!(!Grounder::new(c).enabled());
}
