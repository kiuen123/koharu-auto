use std::path::{Path, PathBuf};

const MAX_TITLE_UTF16_LEN: usize = 100;
const MAX_PROJECT_TITLE_UTF16_LEN: usize = 60;
const RESERVED_WINDOWS_NAMES: [&str; 22] = [
    "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8",
    "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
];

fn is_forbidden_char(c: char) -> bool {
    matches!(c, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*') || c.is_control()
}

fn trim_trailing_dots_and_spaces(s: &str) -> &str {
    s.trim_end_matches(|c: char| c == '.' || c.is_whitespace())
}

fn is_reserved_windows_name(name: &str) -> bool {
    let stem = name.split('.').next().unwrap_or("").trim_end_matches(' ');
    RESERVED_WINDOWS_NAMES
        .iter()
        .any(|reserved| stem.eq_ignore_ascii_case(reserved))
}

fn short_id(id: &str) -> String {
    id.chars()
        .filter(char::is_ascii_alphanumeric)
        .take(8)
        .collect()
}

pub fn sanitize_title(title: &str) -> String {
    let replaced: String = title
        .chars()
        .map(|c| if is_forbidden_char(c) { ' ' } else { c })
        .collect();
    let collapsed = replaced.split_whitespace().collect::<Vec<_>>().join(" ");
    let trimmed = trim_trailing_dots_and_spaces(&collapsed);

    let mut utf16_len = 0;
    let mut truncated = String::new();
    for ch in trimmed.chars() {
        let ch_len = ch.len_utf16();
        if utf16_len + ch_len > MAX_TITLE_UTF16_LEN {
            break;
        }
        truncated.push(ch);
        utf16_len += ch_len;
    }

    let final_name = trim_trailing_dots_and_spaces(&truncated);
    if final_name.is_empty() {
        return "untitled".to_owned();
    }

    if is_reserved_windows_name(final_name) {
        format!("_{final_name}")
    } else {
        final_name.to_owned()
    }
}

pub fn manga_dir_name(title: &str, manga_id: &str, taken: bool) -> String {
    let base = sanitize_title(title);
    if !taken {
        return base;
    }

    let suffix = short_id(manga_id);
    if suffix.is_empty() {
        base
    } else {
        format!("{base}-{suffix}")
    }
}

pub fn chapter_dir_name(chapter: Option<&str>, chapter_id: &str) -> String {
    let Some(raw) = chapter.map(str::trim).filter(|s| !s.is_empty()) else {
        return format!("oneshot-{}", short_id(chapter_id));
    };

    let mut parts = raw.split('.');
    let int_part = parts.next().unwrap_or("");
    let frac_parts: Vec<&str> = parts.collect();
    if !int_part.is_empty()
        && int_part.bytes().all(|b| b.is_ascii_digit())
        && frac_parts
            .iter()
            .all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()))
    {
        let stripped = int_part.trim_start_matches('0');
        let normalized = if stripped.is_empty() { "0" } else { stripped };
        let padded = format!("{normalized:0>3}");
        if frac_parts.is_empty() {
            return padded;
        }
        return format!("{padded}.{}", frac_parts.join("."));
    }

    sanitize_title(raw)
}

pub fn page_file_name(index_from_1: usize, ext: &str) -> String {
    let clean_ext = ext.trim().trim_start_matches('.').to_ascii_lowercase();
    format!("{index_from_1:03}.{clean_ext}")
}

pub fn chapter_path(root: &Path, manga_dir: &str, lang: &str, chapter_dir: &str) -> PathBuf {
    root.join(manga_dir).join(lang).join(chapter_dir)
}

pub fn project_file_path(vi_dir: &Path, name: &str) -> PathBuf {
    vi_dir.join(format!("{name}.khr"))
}

pub fn project_name(manga_dir: &str, lang: &str, chapter_dir: &str) -> String {
    let mut utf16_len = 0;
    let mut end = 0;
    for (idx, ch) in manga_dir.char_indices() {
        let ch_len = ch.len_utf16();
        if utf16_len + ch_len > MAX_PROJECT_TITLE_UTF16_LEN {
            break;
        }
        utf16_len += ch_len;
        end = idx + ch.len_utf8();
    }
    let title = trim_trailing_dots_and_spaces(&manga_dir[..end]);
    format!("{title}-{lang}-{chapter_dir}")
}

#[cfg(test)]
mod tests {
    use super::*;

    const FORBIDDEN: [char; 9] = ['<', '>', ':', '"', '/', '\\', '|', '?', '*'];

    #[test]
    fn sanitize_strips_forbidden_chars() {
        let cleaned = sanitize_title("Re:Zero?");
        assert!(!cleaned.chars().any(|c| FORBIDDEN.contains(&c)));
        assert!(!cleaned.chars().any(char::is_control));
        assert_eq!(cleaned, "Re Zero");
    }

    #[test]
    fn sanitize_handles_reserved_windows_names() {
        for name in ["CON", "con", "PRN", "AUX", "NUL", "COM1", "LPT9", "CON.txt"] {
            let cleaned = sanitize_title(name);
            let stem = cleaned.split('.').next().unwrap_or("");
            assert_ne!(
                stem.to_ascii_uppercase(),
                name.split('.').next().unwrap_or("").to_ascii_uppercase(),
                "reserved name {name} was not escaped: {cleaned}"
            );
            assert!(!cleaned.is_empty());
        }
    }

    #[test]
    fn sanitize_handles_empty_whitespace_and_trailing_dots() {
        assert!(!sanitize_title("").is_empty());
        assert!(!sanitize_title("   ").is_empty());
        assert!(!sanitize_title("...").is_empty());
        assert!(!sanitize_title("???").is_empty());

        let trailing = sanitize_title("My Manga... ");
        assert!(!trailing.ends_with('.'));
        assert!(!trailing.ends_with(' '));
        assert_eq!(trailing, "My Manga");
    }

    #[test]
    fn sanitize_truncates_very_long_titles_safely() {
        let long = "a".repeat(300);
        let cleaned = sanitize_title(&long);
        assert!(cleaned.encode_utf16().count() <= 100);
        assert!(!cleaned.is_empty());

        let dot_at_cut = format!("{}.{}", "a".repeat(99), "b".repeat(50));
        let cleaned_dot = sanitize_title(&dot_at_cut);
        assert!(cleaned_dot.encode_utf16().count() <= 100);
        assert!(!cleaned_dot.ends_with('.'));
    }

    #[test]
    fn manga_dir_name_appends_short_id_only_when_taken() {
        let id = "12345678-abcd-ef01-2345-6789abcdef01";
        assert_eq!(manga_dir_name("Re:Zero?", id, false), "Re Zero");
        assert_eq!(manga_dir_name("Re:Zero?", id, true), "Re Zero-12345678");
    }

    #[test]
    fn chapter_dir_name_formats_numbers_and_oneshots() {
        let id = "abcdef12-3456-7890-abcd-ef1234567890";
        assert_eq!(chapter_dir_name(Some("1"), id), "001");
        assert_eq!(chapter_dir_name(Some("10.5"), id), "010.5");
        assert_eq!(chapter_dir_name(Some("1000"), id), "1000");
        assert_eq!(chapter_dir_name(Some("01"), id), "001");
        assert_eq!(chapter_dir_name(Some("0"), id), "000");
        assert_eq!(chapter_dir_name(None, id), "oneshot-abcdef12");
        assert_eq!(chapter_dir_name(Some(""), id), "oneshot-abcdef12");
        assert_eq!(chapter_dir_name(Some("   "), id), "oneshot-abcdef12");
    }

    #[test]
    fn page_file_name_pads_index_and_normalizes_extension() {
        assert_eq!(page_file_name(1, "jpg"), "001.jpg");
        assert_eq!(page_file_name(12, ".PNG"), "012.png");
        assert_eq!(page_file_name(1000, "jpg"), "1000.jpg");
    }

    #[test]
    fn chapter_path_joins_root_manga_lang_chapter() {
        let root = Path::new("truyen");
        let path = chapter_path(root, "Re Zero", "en", "001");
        assert_eq!(
            path,
            PathBuf::from("truyen")
                .join("Re Zero")
                .join("en")
                .join("001")
        );
    }

    #[test]
    fn project_file_path_appends_khr_without_stripping_decimal_dot() {
        let vi_dir = Path::new("truyen/Re Zero/vi/007.5");
        assert_eq!(
            project_file_path(vi_dir, "007.5"),
            vi_dir.join("007.5.khr")
        );
        assert_eq!(
            project_file_path(Path::new("vi/023"), "023"),
            PathBuf::from("vi/023").join("023.khr")
        );
    }

    #[test]
    fn project_name_formats_title_lang_chapter_and_preserves_decimal_and_oneshot() {
        assert_eq!(
            project_name("Ichigo-chan on Sundays", "vi", "025"),
            "Ichigo-chan on Sundays-vi-025"
        );
        let dec = project_name("Re Zero", "vi", "007.5");
        assert!(dec.ends_with("-vi-007.5"), "got: {dec}");
        assert_eq!(
            project_file_path(Path::new("vi/007.5"), &dec),
            PathBuf::from("vi/007.5").join("Re Zero-vi-007.5.khr")
        );
        assert_eq!(
            project_name("Re Zero", "vi", "oneshot-abc12345"),
            "Re Zero-vi-oneshot-abc12345"
        );
    }

    #[test]
    fn project_name_truncates_title_at_60_utf16_units_safely() {
        let long_ascii = "a".repeat(70);
        assert_eq!(
            project_name(&long_ascii, "vi", "025"),
            format!("{}-vi-025", "a".repeat(60))
        );

        // 59 ASCII + 1 non-BMP char (2 UTF-16 units) = 61 -> must drop the emoji, keep 59.
        let split_boundary = format!("{}😀", "a".repeat(59));
        let res_split = project_name(&split_boundary, "vi", "025");
        assert_eq!(res_split, format!("{}-vi-025", "a".repeat(59)));

        // 58 ASCII + 1 non-BMP char (2 UTF-16 units) + 'b' = 61 -> fits exactly 60.
        let exact_boundary = format!("{}😀b", "a".repeat(58));
        let res_exact = project_name(&exact_boundary, "vi", "025");
        assert_eq!(res_exact, format!("{}😀-vi-025", "a".repeat(58)));

        // Trailing dot and space exposed by truncation must be stripped.
        let trailing_punct = format!("{}. b", "a".repeat(58));
        assert_eq!(
            project_name(&trailing_punct, "vi", "025"),
            format!("{}-vi-025", "a".repeat(58))
        );
    }
}
