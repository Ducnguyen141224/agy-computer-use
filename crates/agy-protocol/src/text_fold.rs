use unicode_normalization::char::is_combining_mark;
use unicode_normalization::UnicodeNormalization;

/// JavaScript `Math.round(x)` semantics (`Math.round(-2.5) == -2`, `(2.5) -> 3`).
#[inline]
pub fn js_math_round(x: f64) -> i64 {
    if !x.is_finite() {
        return 0;
    }
    // In JS, Math.round(-0.5) is -0 (0 as integer), Math.round(-2.5) is -2.
    (x + 0.5).floor() as i64
}

/// Folds search text with NFD combining-mark removal, Vietnamese `đ/Đ -> d`,
/// lowercase conversion, and whitespace collapsing, matching `DesktopService.FoldSearchText`.
pub fn fold_search_text(input: &str) -> String {
    if input.is_empty() {
        return String::new();
    }
    let mut out = String::with_capacity(input.len());
    let mut in_space = true;
    for ch in input.nfd() {
        if is_combining_mark(ch) {
            continue;
        }
        if ch.is_whitespace() {
            if !in_space {
                out.push(' ');
                in_space = true;
            }
            continue;
        }
        in_space = false;
        match ch {
            'đ' | 'Đ' => out.push('d'),
            _ => {
                for lc in ch.to_lowercase() {
                    out.push(lc);
                }
            }
        }
    }
    if out.ends_with(' ') {
        out.pop();
    }
    out
}

/// Loose case-insensitive + Vietnamese diacritic-insensitive substring match,
/// matching `DesktopService.MatchesLoose`.
pub fn matches_loose(actual: &str, expected: &str) -> bool {
    if expected.is_empty() {
        return true;
    }
    if actual.is_empty() {
        return false;
    }
    if actual.to_lowercase().contains(&expected.to_lowercase()) {
        return true;
    }
    let folded_expected = fold_search_text(expected);
    if folded_expected.is_empty() {
        return true;
    }
    fold_search_text(actual).contains(&folded_expected)
}

/// Normalizes UIA control role aliases matching `DesktopService.NormalizeRole`.
pub fn normalize_role(role: &str) -> String {
    let trimmed = role.trim().to_ascii_lowercase();
    match trimmed.as_str() {
        "textbox" | "textfield" | "textarea" | "searchfield" | "input" => "edit".to_string(),
        "link" => "hyperlink".to_string(),
        "check_box" => "checkbox".to_string(),
        "combo_box" | "dropdown" | "select" => "combobox".to_string(),
        "list_item" => "listitem".to_string(),
        "menu_item" => "menuitem".to_string(),
        "radio_button" | "radio" => "radiobutton".to_string(),
        "tab_item" => "tabitem".to_string(),
        "tree_item" => "treeitem".to_string(),
        "statictext" => "text".to_string(),
        "img" => "image".to_string(),
        _ => trimmed,
    }
}
