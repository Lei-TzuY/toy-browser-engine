use std::{
    env, fs,
    path::{Path, PathBuf},
    sync::OnceLock,
};

use fontdue::{Font, FontSettings, Metrics};

#[derive(Debug, Clone, Copy)]
pub struct LineMetrics {
    pub ascent: f32,
    pub new_line_size: f32,
}

static FONTS: OnceLock<FontSet> = OnceLock::new();

struct LazyFont {
    path: PathBuf,
    loaded: OnceLock<Option<Font>>,
}

impl LazyFont {
    fn get(&self) -> Option<&Font> {
        self.loaded.get_or_init(|| load_font(&self.path)).as_ref()
    }
}

struct FontSet {
    primary: Option<Font>,
    fallbacks: Vec<LazyFont>,
}

impl FontSet {
    fn for_character(&self, character: char) -> Option<&Font> {
        if let Some(font) = &self.primary {
            if font.lookup_glyph_index(character) != 0 {
                return Some(font);
            }
        }
        // Only a missing glyph reaches the bounded fallback list. Parsed
        // fonts and failed paths are cached, so ASCII pages load no CJK font.
        // Prefer a fallback whose glyph has non-empty raster metrics so an
        // outline-less cmap entry cannot shadow a covering fallback font.
        let mut empty_match: Option<&Font> = None;
        // Load the most likely script-specific fallback first. On Windows the
        // symbol and emoji fonts are comparatively expensive; loading both
        // before the Traditional Chinese font can push a confined worker over
        // its per-process memory cap during the first CJK/IME composition.
        let mut candidates: Vec<&LazyFont> = self.fallbacks.iter().collect();
        candidates.sort_by_key(|candidate| fallback_priority(&candidate.path, character));
        for candidate in candidates {
            if let Some(font) = candidate.get() {
                if font.lookup_glyph_index(character) != 0 {
                    if character.is_whitespace() || has_visible_glyph(font, character) {
                        return Some(font);
                    }
                    empty_match.get_or_insert(font);
                }
            }
        }
        empty_match.or_else(|| self.primary.as_ref().or_else(|| self.first_fallback()))
    }

    fn first_fallback(&self) -> Option<&Font> {
        self.fallbacks.iter().find_map(LazyFont::get)
    }

    fn measure(&self, text: &str, font_size: f32) -> f32 {
        text.chars()
            .map(|character| {
                self.for_character(character)
                    .map(|font| font.metrics(character, font_size).advance_width)
                    .unwrap_or_else(|| fallback_advance(character, font_size))
            })
            .sum()
    }

    fn rasterize(&self, character: char, font_size: f32) -> Option<(Metrics, Vec<u8>)> {
        self.for_character(character)
            .map(|font| font.rasterize(character, font_size))
    }
}

pub fn measure_text(text: &str, font_size: f32) -> f32 {
    fonts().measure(text, font_size)
}

pub fn line_metrics(font_size: f32) -> LineMetrics {
    let fonts = fonts();
    fonts
        .primary
        .as_ref()
        .or_else(|| fonts.first_fallback())
        .and_then(|font| font.horizontal_line_metrics(font_size))
        .map(|metrics| LineMetrics {
            ascent: metrics.ascent,
            new_line_size: metrics.new_line_size,
        })
        .unwrap_or(LineMetrics {
            ascent: font_size * 0.8,
            new_line_size: font_size * 1.2,
        })
}

pub fn rasterize(character: char, font_size: f32) -> Option<(Metrics, Vec<u8>)> {
    fonts().rasterize(character, font_size)
}

/// Preload the primary system font into memory before OS syscall lockdown
/// (e.g. Linux `seccomp-bpf`) restricts further `openat` calls.
pub fn preload_primary_font() {
    let _ = fonts();
}

fn fonts() -> &'static FontSet {
    FONTS.get_or_init(|| FontSet {
        primary: font_candidates().iter().find_map(|path| load_font(path)),
        fallbacks: fallback_candidates()
            .into_iter()
            .map(|path| LazyFont {
                path,
                loaded: OnceLock::new(),
            })
            .collect(),
    })
}

fn fallback_priority(path: &Path, character: char) -> u8 {
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();

    if is_cjk_character(character) {
        return match name.as_str() {
            "msjh.ttc" | "notosanscjk-regular.ttc" | "pingfang.ttc" => 0,
            "msyh.ttc" | "wqy-microhei.ttc" | "applesdgothicneo.ttc" => 1,
            "mingliu.ttc" | "hiragino sans gb.ttc" => 2,
            "mingliub.ttc" | "yugothr.ttc" => 3,
            "simsunb.ttf" | "malgun.ttf" => 4,
            "seguisym.ttf" => 8,
            "seguiemj.ttf" => 9,
            _ => 10,
        };
    }

    let code = character as u32;
    if (0x1F000..=0x1FAFF).contains(&code) || (0x2600..=0x27BF).contains(&code) {
        return match name.as_str() {
            "seguiemj.ttf" => 0,
            "seguisym.ttf" => 1,
            _ => 10,
        };
    }

    if (0x2000..=0x2BFF).contains(&code) {
        return match name.as_str() {
            "seguisym.ttf" | "notosanssymbols2-regular.ttf" => 0,
            "seguiemj.ttf" => 1,
            _ => 10,
        };
    }

    10
}

fn is_cjk_character(character: char) -> bool {
    matches!(
        character as u32,
        0x2E80..=0x2EFF
            | 0x2F00..=0x2FDF
            | 0x3000..=0x303F
            | 0x3040..=0x30FF
            | 0x3100..=0x312F
            | 0x31A0..=0x31BF
            | 0x3400..=0x4DBF
            | 0x4E00..=0x9FFF
            | 0xF900..=0xFAFF
            | 0xAC00..=0xD7AF
            | 0x20000..=0x3134F
    )
}

fn has_visible_glyph(font: &Font, character: char) -> bool {
    let metrics = font.metrics(character, 16.0);
    metrics.width > 0 && metrics.height > 0
}

fn load_font(path: &Path) -> Option<Font> {
    fs::read(path)
        .ok()
        .and_then(|bytes| Font::from_bytes(bytes, FontSettings::default()).ok())
}

fn font_candidates() -> Vec<PathBuf> {
    let mut candidates = Vec::new();
    if let Some(path) = env::var_os("BROWSER_ENGINE_FONT") {
        candidates.push(PathBuf::from(path));
    }

    candidates.extend(
        [
            r"C:\Windows\Fonts\segoeui.ttf",
            r"C:\Windows\Fonts\arial.ttf",
            "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf",
            "/usr/share/fonts/truetype/liberation2/LiberationSans-Regular.ttf",
            "/System/Library/Fonts/Supplemental/Arial.ttf",
        ]
        .into_iter()
        .map(Path::new)
        .map(Path::to_path_buf),
    );
    candidates
}

fn fallback_candidates() -> Vec<PathBuf> {
    let mut candidates = Vec::new();
    if let Some(path) = env::var_os("BROWSER_ENGINE_FALLBACK_FONT") {
        candidates.push(PathBuf::from(path));
    }
    candidates.extend(
        [
            r"C:\Windows\Fonts\seguisym.ttf",
            r"C:\Windows\Fonts\seguiemj.ttf",
            r"C:\Windows\Fonts\msjh.ttc",
            r"C:\Windows\Fonts\msyh.ttc",
            r"C:\Windows\Fonts\YuGothR.ttc",
            r"C:\Windows\Fonts\malgun.ttf",
            r"C:\Windows\Fonts\mingliu.ttc",
            r"C:\Windows\Fonts\mingliub.ttc",
            r"C:\Windows\Fonts\simsunb.ttf",
            "/usr/share/fonts/opentype/noto/NotoSansCJK-Regular.ttc",
            "/usr/share/fonts/truetype/noto/NotoSansCJK-Regular.ttc",
            "/usr/share/fonts/truetype/wqy/wqy-microhei.ttc",
            "/usr/share/fonts/truetype/noto/NotoSansSymbols2-Regular.ttf",
            "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf",
            "/System/Library/Fonts/PingFang.ttc",
            "/System/Library/Fonts/AppleSDGothicNeo.ttc",
            "/System/Library/Fonts/Hiragino Sans GB.ttc",
        ]
        .into_iter()
        .map(PathBuf::from),
    );
    candidates
}

fn fallback_advance(character: char, font_size: f32) -> f32 {
    if character.is_whitespace() {
        font_size * 0.33
    } else {
        font_size * 0.6
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_measurement_is_positive() {
        assert!(measure_text("hello", 16.0) > 0.0);
    }

    #[test]
    fn line_height_is_positive() {
        assert!(line_metrics(16.0).new_line_size > 0.0);
    }

    fn fixture_fonts() -> FontSet {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/fonts");
        FontSet {
            primary: load_font(&root.join("primary.ttf")),
            fallbacks: vec![LazyFont {
                path: root.join("fallback.ttf"),
                loaded: OnceLock::new(),
            }],
        }
    }

    #[test]
    fn primary_glyphs_do_not_load_fallbacks_or_change_metrics() {
        let fonts = fixture_fonts();
        assert_eq!(fonts.measure("AA", 20.0), 24.0);
        assert!(fonts.fallbacks[0].loaded.get().is_none());
        assert_eq!(fonts.rasterize('A', 20.0).unwrap().0.advance_width, 12.0);
        assert!(fonts.fallbacks[0].loaded.get().is_none());
    }

    #[test]
    fn missing_glyph_uses_the_same_fallback_for_measurement_and_pixels() {
        let fonts = fixture_fonts();
        assert_eq!(fonts.primary.as_ref().unwrap().lookup_glyph_index('中'), 0);
        let (metrics, bitmap) = fonts.rasterize('中', 20.0).unwrap();
        assert!(bitmap.iter().any(|value| *value != 0));
        assert_eq!(metrics.advance_width, 18.0);
        assert_eq!(
            fonts.measure("A中A", 20.0),
            12.0 + metrics.advance_width + 12.0
        );
        // A missing glyph in every candidate retains the primary's .notdef.
        assert!(std::ptr::eq(
            fonts.for_character('Ω').unwrap(),
            fonts.primary.as_ref().unwrap()
        ));
    }

    #[test]
    fn fallback_list_covers_windows_multiscript_fonts() {
        let paths: Vec<String> = fallback_candidates()
            .into_iter()
            .map(|p| p.to_string_lossy().into_owned())
            .collect();
        let expected = [
            r"C:\Windows\Fonts\seguisym.ttf",
            r"C:\Windows\Fonts\seguiemj.ttf",
            r"C:\Windows\Fonts\msjh.ttc",
            r"C:\Windows\Fonts\msyh.ttc",
            r"C:\Windows\Fonts\YuGothR.ttc",
            r"C:\Windows\Fonts\malgun.ttf",
            r"C:\Windows\Fonts\mingliu.ttc",
            r"C:\Windows\Fonts\mingliub.ttc",
            r"C:\Windows\Fonts\simsunb.ttf",
        ];
        let mut prev_idx = None;
        for name in expected {
            let idx = paths
                .iter()
                .position(|p| p == name)
                .unwrap_or_else(|| panic!("missing fallback candidate {name}"));
            if let Some(prev) = prev_idx {
                assert!(idx > prev, "{name} should appear after previous candidate");
            }
            prev_idx = Some(idx);
        }
    }

    #[test]
    fn script_specific_fallback_priority_avoids_unneeded_font_loads() {
        let cjk = '中';
        let emoji = '😀';
        assert!(
            fallback_priority(Path::new(r"C:\Windows\Fonts\msjh.ttc"), cjk)
                < fallback_priority(Path::new(r"C:\Windows\Fonts\seguisym.ttf"), cjk)
        );
        assert!(
            fallback_priority(Path::new(r"C:\Windows\Fonts\msjh.ttc"), cjk)
                < fallback_priority(Path::new(r"C:\Windows\Fonts\seguiemj.ttf"), cjk)
        );
        assert!(
            fallback_priority(Path::new(r"C:\Windows\Fonts\seguiemj.ttf"), emoji)
                < fallback_priority(Path::new(r"C:\Windows\Fonts\msjh.ttc"), emoji)
        );
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn windows_multiscript_glyphs_rasterize_non_empty() {
        let font_set = fonts();
        for ch in [
            '臺', '簡', '简', 'ㄓ', 'あ', 'カ', '한', '𠮷', '𠀀', '😀', 'Ω',
        ] {
            let font = font_set
                .for_character(ch)
                .unwrap_or_else(|| panic!("missing font for {ch:?}"));
            assert_ne!(
                font.lookup_glyph_index(ch),
                0,
                "expected real glyph index (not .notdef) for {ch:?}"
            );
            let (metrics, bitmap) = font.rasterize(ch, 16.0);
            assert!(
                metrics.width > 0 && metrics.height > 0,
                "expected non-empty raster metrics for {ch:?}: {metrics:?}"
            );
            assert!(
                bitmap.iter().any(|&v| v != 0),
                "expected non-zero inked bitmap for {ch:?}"
            );
        }
    }

    #[test]
    fn whitespace_and_multi_fallback_chain_select_covering_font() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/fonts");
        let chain = FontSet {
            primary: load_font(&root.join("primary.ttf")),
            fallbacks: vec![
                LazyFont {
                    path: root.join("nonexistent-fallback.ttf"),
                    loaded: OnceLock::new(),
                },
                LazyFont {
                    path: root.join("primary.ttf"),
                    loaded: OnceLock::new(),
                },
                LazyFont {
                    path: root.join("fallback.ttf"),
                    loaded: OnceLock::new(),
                },
            ],
        };
        assert!(chain.measure(" ", 16.0) >= 0.0);
        assert!(chain.for_character(' ').is_some());
        let chosen = chain
            .for_character('中')
            .expect("multi-fallback chain should resolve covering font");
        assert!(has_visible_glyph(chosen, '中'));
        assert!(chain.fallbacks[0].loaded.get().is_some());
        assert_eq!(chain.rasterize('中', 20.0).unwrap().0.advance_width, 18.0);
    }
}
