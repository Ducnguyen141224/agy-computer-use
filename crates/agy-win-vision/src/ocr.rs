use crate::canvas::RawBitmap;
use crate::types::RectI;
use agy_protocol::{fold_search_text, matches_loose, AgyError, AgyResult};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};
use windows::Foundation::{AsyncOperationCompletedHandler, AsyncStatus};
use windows::Globalization::Language;
use windows::Graphics::Imaging::{BitmapAlphaMode, BitmapPixelFormat, SoftwareBitmap};
use windows::Media::Ocr::{OcrEngine, OcrResult, OcrWord};
use windows::Security::Cryptography::CryptographicBuffer;
use windows::Win32::System::Com::CoIncrementMTAUsage;
use windows::Win32::System::WinRT::{RoInitialize, RO_INIT_MULTITHREADED};
use windows_core::HSTRING;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OcrWordHit {
    pub text: String,
    pub screen_bounds: RectI,
    pub screen_x: i32,
    pub screen_y: i32,
    pub phrase_index: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OcrPhraseHit {
    pub index: usize,
    pub text: String,
    pub screen_bounds: RectI,
    pub screen_x: i32,
    pub screen_y: i32,
    pub words: Vec<OcrWordHit>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OcrScanResult {
    pub text: String,
    pub language: String,
    pub available_languages: Vec<String>,
    pub scale: f64,
    pub row_count: usize,
    pub phrases: Vec<OcrPhraseHit>,
    pub words: Vec<OcrWordHit>,
    pub elapsed_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OcrTargetMatch {
    pub index: usize,
    pub text: String,
    pub screen_bounds: RectI,
    pub screen_x: i32,
    pub screen_y: i32,
}

static MTA_USAGE_PIN: OnceLock<()> = OnceLock::new();

#[inline]
pub fn ensure_winrt_initialized() {
    MTA_USAGE_PIN.get_or_init(|| {
        // SAFETY: Pins process-wide COM MTA usage for the lifetime of the process so short-lived
        // worker/test threads (e.g. `tokio::task::spawn_blocking` or `--test-threads=1`) never drop
        // the MTA reference count to zero and unload cached WinRT factories (`Windows.Media.Ocr.dll`
        // / `Windows.Graphics.Capture.dll`) or `ENGINE_CACHE` / `SHARED_D3D11` instances.
        unsafe {
            let _ = CoIncrementMTAUsage();
        }
    });
    // SAFETY: `RoInitialize` is idempotent per thread; `RPC_E_CHANGED_MODE` simply means COM is already STA on this thread.
    unsafe {
        let _ = RoInitialize(RO_INIT_MULTITHREADED);
    }
}

static ENGINE_CACHE: OnceLock<Mutex<HashMap<String, OcrEngine>>> = OnceLock::new();

fn engine_cache() -> &'static Mutex<HashMap<String, OcrEngine>> {
    ENGINE_CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

pub fn available_ocr_languages() -> Vec<String> {
    ensure_winrt_initialized();
    let Ok(list) = OcrEngine::AvailableRecognizerLanguages() else {
        return Vec::new();
    };
    let mut out = Vec::new();
    let count = list.Size().unwrap_or(0);
    for i in 0..count {
        if let Ok(lang) = list.GetAt(i) {
            if let Ok(tag) = lang.LanguageTag() {
                out.push(tag.to_string_lossy());
            }
        }
    }
    out
}

pub fn resolve_ocr_engine(requested_language: Option<&str>) -> AgyResult<(OcrEngine, Vec<String>)> {
    ensure_winrt_initialized();
    let available = available_ocr_languages();
    let req_trimmed = requested_language
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("auto");
    let cache_key = req_trimmed.to_ascii_lowercase();

    if let Ok(guard) = engine_cache().lock() {
        if let Some(cached) = guard.get(&cache_key) {
            return Ok((cached.clone(), available));
        }
    }

    if req_trimmed.eq_ignore_ascii_case("auto") {
        let mut engine = OcrEngine::TryCreateFromUserProfileLanguages().ok();
        if engine.is_none() {
            if let Ok(ime_tag) = Language::CurrentInputMethodLanguageTag() {
                if !ime_tag.is_empty() && Language::IsWellFormed(&ime_tag).unwrap_or(false) {
                    if let Ok(lang) = Language::CreateLanguage(&ime_tag) {
                        engine = OcrEngine::TryCreateFromLanguage(&lang).ok();
                    }
                }
            }
        }
        if engine.is_none() {
            if let Ok(langs) = OcrEngine::AvailableRecognizerLanguages() {
                let count = langs.Size().unwrap_or(0);
                for i in 0..count {
                    if let Ok(lang) = langs.GetAt(i) {
                        if let Ok(created) = OcrEngine::TryCreateFromLanguage(&lang) {
                            engine = Some(created);
                            break;
                        }
                    }
                }
            }
        }
        let Some(resolved) = engine else {
            return Err(AgyError::with_details(
                "OCR_UNAVAILABLE",
                "No Windows OCR recognizer language pack is installed.",
                json!({ "available_languages": available }),
            ));
        };
        if let Ok(mut guard) = engine_cache().lock() {
            guard.insert(cache_key, resolved.clone());
        }
        return Ok((resolved, available));
    }

    let req_h = HSTRING::from(req_trimmed);
    if !Language::IsWellFormed(&req_h).unwrap_or(false) {
        return Err(AgyError::with_details(
            "INVALID_ARGUMENT",
            format!("Malformed OCR language tag '{req_trimmed}'."),
            json!({
                "requested_language": req_trimmed,
                "available_languages": available
            }),
        ));
    }

    let mut engine = Language::CreateLanguage(&req_h)
        .ok()
        .and_then(|l| OcrEngine::TryCreateFromLanguage(&l).ok());

    if engine.is_none() {
        let primary = req_trimmed.split('-').next().unwrap_or(req_trimmed);
        if let Ok(langs) = OcrEngine::AvailableRecognizerLanguages() {
            let count = langs.Size().unwrap_or(0);
            for i in 0..count {
                if let Ok(lang) = langs.GetAt(i) {
                    if let Ok(tag) = lang.LanguageTag() {
                        let tag_str = tag.to_string_lossy();
                        let tag_primary = tag_str.split('-').next().unwrap_or(&tag_str);
                        if tag_primary.eq_ignore_ascii_case(primary) {
                            if let Ok(created) = OcrEngine::TryCreateFromLanguage(&lang) {
                                engine = Some(created);
                                break;
                            }
                        }
                    }
                }
            }
        }
    }

    let Some(resolved) = engine else {
        let avail_list = if available.is_empty() {
            "none".to_string()
        } else {
            available.join(", ")
        };
        return Err(AgyError::with_details(
            "OCR_LANGUAGE_UNAVAILABLE",
            format!(
                "Windows OCR language '{req_trimmed}' is not installed. Available: {avail_list}."
            ),
            json!({
                "requested_language": req_trimmed,
                "available_languages": available
            }),
        ));
    };

    if let Ok(mut guard) = engine_cache().lock() {
        guard.insert(cache_key, resolved.clone());
    }
    Ok((resolved, available))
}

/// Zero-disk in-RAM conversion from `RawBitmap` (BGRA8) to WinRT `SoftwareBitmap`.
pub fn to_software_bitmap(bitmap: &RawBitmap) -> AgyResult<SoftwareBitmap> {
    ensure_winrt_initialized();
    if bitmap.width == 0 || bitmap.height == 0 {
        return Err(AgyError::new(
            "CAPTURE_UNAVAILABLE",
            "OCR source bitmap is empty.",
        ));
    }
    let ibuf = CryptographicBuffer::CreateFromByteArray(&bitmap.bgra).map_err(|e| {
        AgyError::new(
            "CAPTURE_UNAVAILABLE",
            format!("Could not wrap BGRA buffer into WinRT IBuffer: {e}"),
        )
    })?;
    SoftwareBitmap::CreateCopyWithAlphaFromBuffer(
        &ibuf,
        BitmapPixelFormat::Bgra8,
        bitmap.width as i32,
        bitmap.height as i32,
        BitmapAlphaMode::Ignore,
    )
    .or_else(|_| {
        SoftwareBitmap::CreateCopyFromBuffer(
            &ibuf,
            BitmapPixelFormat::Bgra8,
            bitmap.width as i32,
            bitmap.height as i32,
        )
    })
    .map_err(|e| {
        AgyError::new(
            "CAPTURE_UNAVAILABLE",
            format!("Could not create SoftwareBitmap from RAM buffer: {e}"),
        )
    })
}

fn await_ocr_operation(
    engine: &OcrEngine,
    sb: &SoftwareBitmap,
    timeout_ms: u32,
) -> AgyResult<OcrResult> {
    let op = engine.RecognizeAsync(sb).map_err(|e| {
        AgyError::new(
            "OCR_UNAVAILABLE",
            format!("OcrEngine::RecognizeAsync failed: {e}"),
        )
    })?;
    let pair = Arc::new((Mutex::new(false), Condvar::new()));
    let pair_clone = Arc::clone(&pair);
    let _ = op.SetCompleted(&AsyncOperationCompletedHandler::new(move |_, _| {
        let (lock, cv) = &*pair_clone;
        if let Ok(mut done) = lock.lock() {
            *done = true;
            cv.notify_all();
        }
        Ok(())
    }));

    let deadline = Instant::now() + Duration::from_millis(timeout_ms.clamp(200, 8000) as u64);
    let (lock, cv) = &*pair;
    let mut done = lock.lock().unwrap_or_else(|e| e.into_inner());
    while !*done && op.Status().unwrap_or(AsyncStatus::Started) == AsyncStatus::Started {
        let now = Instant::now();
        if now >= deadline {
            let _ = op.Cancel();
            return Err(AgyError::new(
                "OCR_TIMEOUT",
                "Local Windows OCR exceeded the time budget.",
            ));
        }
        let wait_slice = (deadline - now).min(Duration::from_millis(25));
        let (next_done, _) = cv
            .wait_timeout(done, wait_slice)
            .unwrap_or_else(|e| e.into_inner());
        done = next_done;
    }
    drop(done);

    let res = op.GetResults();
    let _ = sb.Close();
    res.map_err(|e| AgyError::new("OCR_UNAVAILABLE", format!("Windows OCR failed: {e}")))
}

pub fn recognize_png_bytes(
    png_bytes: &[u8],
    language: Option<&str>,
    timeout_ms: u32,
) -> AgyResult<OcrScanResult> {
    let bmp = RawBitmap::from_png_bytes(png_bytes)?;
    let region = RectI::from_xywh(0, 0, bmp.width as i32, bmp.height as i32);
    recognize_bitmap(&bmp, region, language, timeout_ms)
}

pub fn recognize_bitmap(
    source_bitmap: &RawBitmap,
    screen_region: RectI,
    language: Option<&str>,
    timeout_ms: u32,
) -> AgyResult<OcrScanResult> {
    let started = Instant::now();
    let crop_w = source_bitmap.width;
    let crop_h = source_bitmap.height;
    if crop_w == 0 || crop_h == 0 {
        return Err(AgyError::new(
            "CAPTURE_UNAVAILABLE",
            "OCR source bitmap is empty.",
        ));
    }

    let (engine, available) = resolve_ocr_engine(language)?;
    let max_dim = OcrEngine::MaxImageDimension()
        .unwrap_or(4096)
        .clamp(256, 8192);
    let max_allowed = (max_dim as f64) / (crop_w.max(crop_h) as f64);
    let target_scale = if max_allowed < 1.0 {
        max_allowed
    } else if crop_w < 160 || crop_h < 44 {
        2.0f64.min(max_allowed)
    } else {
        1.0
    };

    let run_pass = |scale: f64| -> AgyResult<(OcrResult, u32, u32, f64)> {
        let w = ((crop_w as f64) * scale).round().clamp(1.0, max_dim as f64) as u32;
        let h = ((crop_h as f64) * scale).round().clamp(1.0, max_dim as f64) as u32;
        let sb = if w != crop_w || h != crop_h {
            let scaled = source_bitmap.resize_bilinear(w, h)?;
            to_software_bitmap(&scaled)?
        } else {
            to_software_bitmap(source_bitmap)?
        };
        let elapsed = started.elapsed().as_millis() as u32;
        let budget = timeout_ms.saturating_sub(elapsed).clamp(200, 8000);
        let res = await_ocr_operation(&engine, &sb, budget)?;
        Ok((res, w, h, (w as f64) / (crop_w as f64)))
    };

    let (mut ocr_result, mut ocr_w, mut ocr_h, mut scale_x) = run_pass(target_scale)?;
    let initial_lines = ocr_result
        .Lines()
        .ok()
        .and_then(|l| l.Size().ok())
        .unwrap_or(0);
    if initial_lines == 0
        && (target_scale - 1.0).abs() < 1e-6
        && max_allowed >= 1.8
        && (crop_w as u64) * (crop_h as u64) <= 260_000
        && (started.elapsed().as_millis() as u32).saturating_add(250) < timeout_ms
    {
        (ocr_result, ocr_w, ocr_h, scale_x) = run_pass(2.0f64.min(max_allowed))?;
    }

    let eff_region = if screen_region.is_empty() {
        RectI::from_xywh(0, 0, crop_w as i32, crop_h as i32)
    } else {
        screen_region
    };
    let map_x = (eff_region.width() as f64) / (ocr_w as f64);
    let map_y = (eff_region.height() as f64) / (ocr_h as f64);

    let map_rect = |rx: f32, ry: f32, rw: f32, rh: f32| -> RectI {
        let l = eff_region.left + ((rx as f64) * map_x).floor() as i32;
        let t = eff_region.top + ((ry as f64) * map_y).floor() as i32;
        let rr = eff_region.left + (((rx + rw) as f64) * map_x).ceil() as i32;
        let b = eff_region.top + (((ry + rh) as f64) * map_y).ceil() as i32;
        let candidate = RectI::from_ltrb(l, t, (l + 1).max(rr), (t + 1).max(b));
        let clamped = candidate.intersect(&eff_region);
        if !clamped.is_empty() {
            clamped
        } else {
            RectI::from_xywh(
                l.clamp(eff_region.left, (eff_region.right - 1).max(eff_region.left)),
                t.clamp(eff_region.top, (eff_region.bottom - 1).max(eff_region.top)),
                1,
                1,
            )
        }
    };

    #[derive(Clone)]
    struct RawSegment {
        text: String,
        bounds: RectI,
        words: Vec<(String, RectI)>,
    }

    let mut raw_segments: Vec<RawSegment> = Vec::new();
    if let Ok(lines) = ocr_result.Lines() {
        let line_count = lines.Size().unwrap_or(0);
        for li in 0..line_count {
            let Ok(line) = lines.GetAt(li) else {
                continue;
            };
            let Ok(words_vec) = line.Words() else {
                continue;
            };
            let wcount = words_vec.Size().unwrap_or(0);
            if wcount == 0 {
                continue;
            }
            let mut words: Vec<OcrWord> = Vec::with_capacity(wcount as usize);
            for wi in 0..wcount {
                if let Ok(w) = words_vec.GetAt(wi) {
                    words.push(w);
                }
            }
            if words.is_empty() {
                continue;
            }

            let flush_segment = |seg: &[OcrWord], dest: &mut Vec<RawSegment>| {
                let mut mapped_words = Vec::with_capacity(seg.len());
                let mut union = RectI::default();
                let mut sb_text = String::new();
                for w in seg {
                    let Ok(raw_t) = w.Text() else {
                        continue;
                    };
                    let t_str = raw_t.to_string_lossy();
                    let trimmed = t_str.trim();
                    if trimmed.is_empty() {
                        continue;
                    }
                    let Ok(br) = w.BoundingRect() else {
                        continue;
                    };
                    let wb = map_rect(br.X, br.Y, br.Width, br.Height);
                    union = union.union(&wb);
                    if !sb_text.is_empty() {
                        sb_text.push(' ');
                    }
                    sb_text.push_str(trimmed);
                    mapped_words.push((trimmed.to_string(), wb));
                }
                if !mapped_words.is_empty() && !sb_text.is_empty() {
                    dest.push(RawSegment {
                        text: sb_text,
                        bounds: union,
                        words: mapped_words,
                    });
                }
            };

            let mut cur_words: Vec<OcrWord> = vec![words[0].clone()];
            for i in 1..words.len() {
                let prev_br = words[i - 1].BoundingRect().unwrap_or_default();
                let cur_br = words[i].BoundingRect().unwrap_or_default();
                let min_h = (prev_br.Height.min(cur_br.Height) as f64).max(1.0);
                let gap = (cur_br.X - (prev_br.X + prev_br.Width)) as f64;
                if gap > 0.95 * min_h {
                    flush_segment(&cur_words, &mut raw_segments);
                    cur_words.clear();
                    cur_words.push(words[i].clone());
                } else {
                    cur_words.push(words[i].clone());
                }
            }
            flush_segment(&cur_words, &mut raw_segments);
        }
    }

    // Visual row-band grouping (fixes column-first ordering in multi-column UIs)
    raw_segments.sort_by(|a, b| {
        a.bounds
            .top
            .cmp(&b.bounds.top)
            .then_with(|| a.bounds.left.cmp(&b.bounds.left))
    });

    let mut rows: Vec<Vec<RawSegment>> = Vec::new();
    for seg in raw_segments {
        let seg_cy = (seg.bounds.top as f64) + (seg.bounds.height() as f64) * 0.5;
        let mut matched_row: Option<usize> = None;
        for (ri, row) in rows.iter().enumerate() {
            let r_top = row.iter().map(|x| x.bounds.top).min().unwrap_or(0);
            let r_bot = row.iter().map(|x| x.bounds.bottom).max().unwrap_or(0);
            let r_h = (r_bot - r_top).max(1);
            let r_cy = (r_top as f64) + (r_h as f64) * 0.5;
            let overlap = r_bot.min(seg.bounds.bottom) - r_top.max(seg.bounds.top);
            let min_h = r_h.min(seg.bounds.height()).max(1) as f64;
            let max_h = r_h.max(seg.bounds.height()).max(1) as f64;
            if (overlap as f64) >= 0.42 * min_h || (seg_cy - r_cy).abs() <= 0.45 * max_h {
                matched_row = Some(ri);
                break;
            }
        }
        if let Some(idx) = matched_row {
            rows[idx].push(seg);
        } else {
            rows.push(vec![seg]);
        }
    }

    rows.sort_by(|a, b| {
        let a_top = a.iter().map(|x| x.bounds.top).min().unwrap_or(0);
        let b_top = b.iter().map(|x| x.bounds.top).min().unwrap_or(0);
        a_top.cmp(&b_top)
    });

    let mut final_phrases = Vec::new();
    let mut final_words = Vec::new();
    let mut full_text = String::new();
    let mut phrase_idx = 0usize;

    for mut row in rows.iter().cloned() {
        row.sort_by_key(|a| a.bounds.left);
        if !full_text.is_empty() {
            full_text.push('\n');
        }
        for (ri, seg) in row.into_iter().enumerate() {
            if ri > 0 {
                full_text.push_str("  ");
            }
            full_text.push_str(&seg.text);
            phrase_idx += 1;
            let mut word_hits = Vec::with_capacity(seg.words.len());
            for (wt, wb) in seg.words {
                let wh = OcrWordHit {
                    text: wt,
                    screen_bounds: wb,
                    screen_x: wb.left + wb.width() / 2,
                    screen_y: wb.top + wb.height() / 2,
                    phrase_index: phrase_idx,
                };
                final_words.push(wh.clone());
                word_hits.push(wh);
            }
            let pb = seg.bounds;
            final_phrases.push(OcrPhraseHit {
                index: phrase_idx,
                text: seg.text,
                screen_bounds: pb,
                screen_x: pb.left + pb.width() / 2,
                screen_y: pb.top + pb.height() / 2,
                words: word_hits,
            });
        }
    }

    let recognizer_tag = engine
        .RecognizerLanguage()
        .ok()
        .and_then(|l| l.LanguageTag().ok())
        .map(|s| s.to_string_lossy())
        .unwrap_or_else(|| "en-US".to_string());

    Ok(OcrScanResult {
        text: full_text,
        language: recognizer_tag,
        available_languages: available,
        scale: scale_x,
        row_count: rows.len(),
        phrases: final_phrases,
        words: final_words,
        elapsed_ms: started.elapsed().as_millis() as u64,
    })
}

/// Ported 1-to-1 from `LocalOcr.MatchTargets`:
/// - In `exact: true`, never matches a sub-span (`"Save"`) inside a multi-word phrase (`"Don't Save"`).
/// - In `exact: false`, prefers the tightest consecutive word span matching `query` (including Vietnamese diacritic folding).
/// - Falls back to diacritic-folded whole-phrase equality if `exact: true` had 0 strict matches due to OCR tone-mark drop.
pub fn match_ocr_targets(scan: &OcrScanResult, query: &str, exact: bool) -> Vec<OcrTargetMatch> {
    let clean_query: String = query.split_whitespace().collect::<Vec<_>>().join(" ");
    if clean_query.is_empty() {
        return Vec::new();
    }
    let folded_query = fold_search_text(&clean_query);

    let text_match = |candidate: &str| -> bool {
        let clean_cand: String = candidate.split_whitespace().collect::<Vec<_>>().join(" ");
        if exact {
            clean_cand.eq_ignore_ascii_case(&clean_query)
                || clean_cand.to_lowercase() == clean_query.to_lowercase()
        } else {
            matches_loose(&clean_cand, &clean_query)
        }
    };

    let mut matches: Vec<OcrTargetMatch> = Vec::new();
    for phrase in &scan.phrases {
        let mut best_span: Option<OcrTargetMatch> = None;
        let mut best_word_len = usize::MAX;
        let words = &phrase.words;

        for start in 0..words.len() {
            let mut sb = String::new();
            let mut union = RectI::default();
            for end in start..words.len() {
                if !sb.is_empty() {
                    sb.push(' ');
                }
                sb.push_str(&words[end].text);
                union = union.union(&words[end].screen_bounds);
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
        for phrase in &scan.phrases {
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

    matches
}

pub fn format_browser_ocr_json(scan: &OcrScanResult) -> Value {
    let phrases: Vec<Value> = scan
        .phrases
        .iter()
        .map(|p| {
            let words: Vec<Value> = p
                .words
                .iter()
                .map(|w| {
                    json!({
                        "text": w.text,
                        "x": w.screen_x,
                        "y": w.screen_y,
                        "bounds": {
                            "x": w.screen_bounds.left,
                            "y": w.screen_bounds.top,
                            "width": w.screen_bounds.width(),
                            "height": w.screen_bounds.height()
                        }
                    })
                })
                .collect();
            json!({
                "index": p.index,
                "text": p.text,
                "x": p.screen_x,
                "y": p.screen_y,
                "bounds": {
                    "x": p.screen_bounds.left,
                    "y": p.screen_bounds.top,
                    "width": p.screen_bounds.width(),
                    "height": p.screen_bounds.height()
                },
                "words": words
            })
        })
        .collect();
    json!({
        "text": scan.text,
        "language": scan.language,
        "available_languages": scan.available_languages,
        "scale": (scan.scale * 100.0).round() / 100.0,
        "line_count": scan.row_count,
        "word_count": scan.words.len(),
        "elapsed_ms": scan.elapsed_ms,
        "phrases": phrases
    })
}
