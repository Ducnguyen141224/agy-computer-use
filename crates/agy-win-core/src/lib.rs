pub mod act;
pub mod args;
pub mod clipboard;
pub mod events;
pub mod filters;
pub mod native;
pub mod notifications;
pub mod observe;
pub mod query;
pub mod read;
pub mod session;
pub mod sta;
pub mod state;
pub mod system;
pub mod uia;
pub mod validation;

pub use agy_protocol::{
    fold_search_text, matches_loose, normalize_role, AgyError, AgyResult, HostBridge,
    NoopVisionHooks, VisionHooks,
};
pub use clipboard::build_cf_html_payload;
pub use filters::{match_ocr_targets, OcrPhraseItem, OcrTargetMatch, OcrWordItem};
pub use native::{extended_frame_bounds, interactive_desktop, list_displays, DisplayInfo, WinRect};
pub use observe::{format_owned_popup_tree, format_ui_tree};
pub use read::page_overlap;
pub use sta::{is_control_mutation, WinCoreService};
pub use state::{ItemBounds, UiItem, WindowEntry};
