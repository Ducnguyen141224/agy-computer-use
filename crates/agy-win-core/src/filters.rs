use crate::args::{arg_flag, arg_text, safe_text_prefix, utf16_len};
use crate::native::WinRect;
use crate::uia::{
    toggle_state_is_indeterminate, toggle_state_is_on, UiaElem, CT_COMBOBOX, CT_RADIOBUTTON,
};
pub use agy_protocol::{fold_search_text, matches_loose, normalize_role};
use agy_protocol::{AgyError, AgyResult};
use serde_json::Value;
use windows::Win32::UI::Accessibility::{
    ExpandCollapseState_Expanded, ExpandCollapseState_PartiallyExpanded,
};

pub fn format_invariant_f64(val: f64) -> String {
    if val == 0.0 {
        "0".to_string()
    } else {
        val.to_string()
    }
}

pub fn read_element_value(elem: &UiaElem) -> AgyResult<String> {
    if let Some(v) = elem.try_read_value_str() {
        return Ok(v);
    }
    if let Some(rp) = elem.range_value_pattern() {
        // SAFETY: Valid `IUIAutomationRangeValuePattern` on STA thread.
        if let Ok(v) = unsafe { rp.CurrentValue() } {
            return Ok(format_invariant_f64(v));
        }
    }
    if elem.control_type_id().ok() == Some(CT_COMBOBOX) {
        if let Some(selected) = elem.try_selection_items() {
            if selected.len() == 1 {
                if let Ok(name) = selected[0].name() {
                    return Ok(name);
                }
            }
        }
    }
    Err(AgyError::new(
        "ACTION_UNSUPPORTED",
        "This control does not expose a readable value or a single combobox selection.",
    ))
}

fn legacy_state(elem: &UiaElem, mask: u32) -> Option<bool> {
    elem.native_u32_prop(30096).map(|bits| (bits & mask) != 0)
}

pub fn filter_state(elem: &UiaElem, state: &str) -> Option<bool> {
    match state {
        "enabled" => elem.is_enabled().ok(),
        "disabled" => elem.is_enabled().ok().map(|b| !b),
        "secure" => elem.is_password().ok(),
        "offscreen" | "hidden" => elem.is_offscreen().ok(),
        "focused" => elem.native_bool_prop(30008),
        "required" => elem.native_bool_prop(30025),
        "invalid" => elem.native_bool_prop(30103).map(|valid| !valid),
        "checked" | "indeterminate" => {
            if let Some(ts) = elem.try_toggle_state() {
                return Some(if state == "checked" {
                    toggle_state_is_on(ts)
                } else {
                    toggle_state_is_indeterminate(ts)
                });
            }
            if state == "checked" && elem.control_type_id().ok() == Some(CT_RADIOBUTTON) {
                if let Some(sel) = elem.try_selected_bool() {
                    return Some(sel);
                }
            }
            Some(false)
        }
        "selected" => Some(elem.try_selected_bool().unwrap_or(false)),
        "expanded" => Some(elem.try_expand_state().is_some_and(|s| {
            s == ExpandCollapseState_Expanded || s == ExpandCollapseState_PartiallyExpanded
        })),
        "haspopup" => {
            if elem.expand_collapse_pattern().is_some() {
                Some(true)
            } else {
                legacy_state(elem, 0x4000_0000)
            }
        }
        "readonly" => elem
            .try_value_is_readonly()
            .or_else(|| legacy_state(elem, 0x40)),
        "multiselectable" => Some(elem.try_can_select_multiple().unwrap_or(false)),
        "modal" => Some(elem.try_is_modal_window().unwrap_or(false)),
        "busy" => legacy_state(elem, 0x800),
        "pressed" => legacy_state(elem, 8),
        _ => None,
    }
}

pub fn text_matches(actual: &str, expected: &str, exact: bool) -> bool {
    if exact {
        eq_ignore_case(actual, expected)
    } else {
        matches_loose(actual, expected)
    }
}

pub fn eq_ignore_case(a: &str, b: &str) -> bool {
    if a == b {
        return true;
    }
    if a.is_ascii() && b.is_ascii() {
        return a.eq_ignore_ascii_case(b);
    }
    a.chars()
        .flat_map(char::to_lowercase)
        .eq(b.chars().flat_map(char::to_lowercase))
}

pub fn starts_with_ignore_case(haystack: &str, needle: &str) -> bool {
    if needle.is_empty() {
        return true;
    }
    if haystack.is_ascii() && needle.is_ascii() {
        return haystack.len() >= needle.len()
            && haystack[..needle.len()].eq_ignore_ascii_case(needle);
    }
    let h_low: String = haystack.chars().flat_map(char::to_lowercase).collect();
    let n_low: String = needle.chars().flat_map(char::to_lowercase).collect();
    h_low.starts_with(&n_low)
}

pub fn contains_ignore_case(haystack: &str, needle: &str) -> bool {
    if needle.is_empty() {
        return true;
    }
    if haystack.is_ascii() && needle.is_ascii() {
        return haystack
            .to_ascii_lowercase()
            .contains(&needle.to_ascii_lowercase());
    }
    let h_low: String = haystack.chars().flat_map(char::to_lowercase).collect();
    let n_low: String = needle.chars().flat_map(char::to_lowercase).collect();
    h_low.contains(&n_low)
}

pub fn extra_filters(
    elem: &UiaElem,
    args: &Value,
    exact: bool,
    complete: &mut bool,
) -> AgyResult<bool> {
    if let Some(id) = arg_text(args, "automation_id", 500)? {
        let actual = elem.automation_id().unwrap_or_default();
        if actual != id {
            return Ok(false);
        }
    }
    if let Some(class_name) = arg_text(args, "class_name", 500)? {
        let actual = elem.class_name().unwrap_or_default();
        if !eq_ignore_case(&actual, &class_name) {
            return Ok(false);
        }
    }
    if let Some(desc) = arg_text(args, "description", 500)? {
        let mut help = elem.help_text().unwrap_or_default();
        if help.is_empty() {
            if let Some(legacy) = elem.native_string_prop(30094) {
                help = legacy;
            }
        }
        if !text_matches(&help, &desc, exact) {
            return Ok(false);
        }
    }
    if let Some(expected_val) = arg_text(args, "value", 500)? {
        if elem.is_password().unwrap_or(false) {
            return Ok(false);
        }
        match read_element_value(elem) {
            Ok(val) => {
                if !text_matches(&val, &expected_val, exact) {
                    return Ok(false);
                }
            }
            Err(e) if e.code == "ACTION_UNSUPPORTED" => return Ok(false),
            Err(e) => return Err(e),
        }
    }
    if let Some(text) = arg_text(args, "text", 500)? {
        let text_any = arg_flag(args, "text_any", false)?;
        let matched_name_or_help = if text_any {
            let nm = elem.name().unwrap_or_default();
            let hp = elem.help_text().unwrap_or_default();
            text_matches(&nm, &text, exact) || text_matches(&hp, &text, exact)
        } else {
            false
        };
        if !matched_name_or_help {
            if elem.is_password().unwrap_or(false) {
                return Ok(false);
            }
            let content = if let Some(doc) = elem.try_document_text(12001) {
                doc
            } else if let Some(val) = elem.try_read_value_str() {
                val
            } else {
                elem.name().unwrap_or_default()
            };
            let content_u16 = utf16_len(&content);
            let prefix = if content_u16 > 12000 {
                safe_text_prefix(&content, 12000)
            } else {
                content.as_str()
            };
            if !text_matches(prefix, &text, exact) {
                if !exact && content_u16 > 12000 {
                    *complete = false;
                }
                return Ok(false);
            }
            if exact && content_u16 > 12000 {
                return Ok(false);
            }
        }
    }
    if let Some(states) = args.get("states").and_then(Value::as_object) {
        for (state_name, expected_val) in states {
            let Some(expected_bool) = expected_val.as_bool() else {
                return Err(AgyError::invalid_argument(format!(
                    "states.{state_name} must be boolean."
                )));
            };
            let Some(actual) = filter_state(elem, state_name) else {
                *complete = false;
                return Ok(false);
            };
            if actual != expected_bool {
                return Ok(false);
            }
        }
    }
    Ok(true)
}

#[derive(Debug, Clone)]
pub struct OcrWordItem {
    pub text: String,
    pub screen_bounds: WinRect,
    pub screen_x: i32,
    pub screen_y: i32,
}

#[derive(Debug, Clone)]
pub struct OcrPhraseItem {
    pub index: usize,
    pub text: String,
    pub screen_bounds: WinRect,
    pub screen_x: i32,
    pub screen_y: i32,
    pub words: Vec<OcrWordItem>,
}

#[derive(Debug, Clone)]
pub struct OcrTargetMatch {
    pub index: usize,
    pub text: String,
    pub screen_bounds: WinRect,
    pub screen_x: i32,
    pub screen_y: i32,
}

fn collapse_ws(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Exact port of `LocalOcr.MatchTargets` (minimal consecutive word span + `exact` safety so
/// `"Save"` never matches inside `"Don't Save"`, plus NFD diacritic fallback).
pub fn match_ocr_targets(
    phrases: &[OcrPhraseItem],
    query: &str,
    exact: bool,
) -> Vec<OcrTargetMatch> {
    let clean_query = collapse_ws(query);
    if clean_query.is_empty() {
        return Vec::new();
    }
    let folded_query = fold_search_text(&clean_query);

    let text_match = |candidate: &str| -> bool {
        let clean_cand = collapse_ws(candidate);
        if exact {
            eq_ignore_case(&clean_cand, &clean_query)
        } else {
            matches_loose(&clean_cand, &clean_query)
        }
    };

    let mut matches: Vec<OcrTargetMatch> = Vec::new();
    for phrase in phrases {
        let mut best_span: Option<OcrTargetMatch> = None;
        let mut best_word_len = usize::MAX;
        let words = &phrase.words;
        for start in 0..words.len() {
            let mut sb = String::new();
            let mut union = WinRect::default();
            for (end, w) in words.iter().enumerate().skip(start) {
                if !sb.is_empty() {
                    sb.push(' ');
                }
                sb.push_str(&w.text);
                union = union.union(&w.screen_bounds);
                let span_len = end - start + 1;
                if span_len >= best_word_len {
                    break;
                }
                if exact {
                    if span_len == words.len() && text_match(&sb) {
                        best_span = Some(OcrTargetMatch {
                            index: matches.len(),
                            text: sb.clone(),
                            screen_bounds: union,
                            screen_x: union.left + union.width() / 2,
                            screen_y: union.top + union.height() / 2,
                        });
                        best_word_len = span_len;
                    }
                } else if text_match(&sb) {
                    let exact_folded =
                        !folded_query.is_empty() && fold_search_text(&sb) == folded_query;
                    best_span = Some(OcrTargetMatch {
                        index: matches.len(),
                        text: sb.clone(),
                        screen_bounds: union,
                        screen_x: union.left + union.width() / 2,
                        screen_y: union.top + union.height() / 2,
                    });
                    best_word_len = span_len;
                    if exact_folded {
                        break;
                    }
                }
            }
        }
        if let Some(mut span) = best_span {
            span.index = matches.len();
            matches.push(span);
        } else if text_match(&phrase.text) {
            matches.push(OcrTargetMatch {
                index: matches.len(),
                text: phrase.text.clone(),
                screen_bounds: phrase.screen_bounds,
                screen_x: phrase.screen_x,
                screen_y: phrase.screen_y,
            });
        }
    }

    if matches.is_empty() && exact && !folded_query.is_empty() {
        for phrase in phrases {
            if fold_search_text(&phrase.text) == folded_query {
                matches.push(OcrTargetMatch {
                    index: matches.len(),
                    text: phrase.text.clone(),
                    screen_bounds: phrase.screen_bounds,
                    screen_x: phrase.screen_x,
                    screen_y: phrase.screen_y,
                });
            }
        }
    }

    // Tier-2 exact consecutive word sub-span fallback when OCR grouped adjacent distinct labels
    // (e.g. `"Confirm Abort"`) into a single phrase, while strictly refusing negated prefixes
    // (so `"Save"` never matches inside `"Don't Save"` / `"Do Not Save"`).
    if matches.is_empty() && exact {
        for phrase in phrases {
            let words = &phrase.words;
            if words.len() < 2 {
                continue;
            }
            for start in 0..words.len() {
                if is_negated_word_prefix(words, start) {
                    continue;
                }
                let mut sb = String::new();
                let mut union = WinRect::default();
                for (end, w) in words.iter().enumerate().skip(start) {
                    if !sb.is_empty() {
                        sb.push(' ');
                    }
                    sb.push_str(&w.text);
                    union = union.union(&w.screen_bounds);
                    let span_len = end - start + 1;
                    if span_len >= words.len() {
                        break;
                    }
                    if text_match(&sb)
                        || (!folded_query.is_empty() && fold_search_text(&sb) == folded_query)
                    {
                        matches.push(OcrTargetMatch {
                            index: matches.len(),
                            text: sb,
                            screen_bounds: union,
                            screen_x: union.left + union.width() / 2,
                            screen_y: union.top + union.height() / 2,
                        });
                        break;
                    }
                }
            }
        }
    }
    matches
}

fn is_negated_word_prefix(words: &[OcrWordItem], start: usize) -> bool {
    if start == 0 {
        return false;
    }
    let prev = words[start - 1]
        .text
        .trim_matches(|c: char| !c.is_alphanumeric() && c != '\'' && c != '’');
    let prev_folded = fold_search_text(prev).replace('’', "'");
    if matches!(
        prev_folded.as_str(),
        "don't" | "dont" | "not" | "no" | "never" | "khong" | "chua"
    ) {
        return true;
    }
    if start >= 2 {
        let prev2 = fold_search_text(&words[start - 2].text);
        if prev2 == "do" && prev_folded == "not" {
            return true;
        }
    }
    false
}
