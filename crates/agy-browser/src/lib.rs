pub mod cdp;
pub mod controller;
pub mod extension_hub;
pub mod js_snippets;
mod live;
pub mod native_host;
pub mod util;

pub use agy_protocol::browser_url;
pub use cdp::{
    read_devtools_active_port_file, CdpConnection, CdpEvent, CdpPage, ElementInfo, FrameRecord,
    IntBounds, IsolatedBrowserProcess, JsDialogInfo, RectBox, RemoteElementHandle,
};
pub use controller::{BrowserController, ChromeProfileInfo, CustomConnectHook};
pub use extension_hub::{
    ensure_extension_hub, loopback_http_json, read_alive_hub_state, reload_connected_extensions,
    run_extension_hub_daemon, ExtensionHubClient, ExtensionRelayHub, ExtensionRelayHubOptions,
    HubInfo,
};
pub use native_host::{
    encode_native_message, ensure_native_messaging_host_registered, read_native_message_from,
    run_native_host_stdio, write_native_message_to,
};
pub use util::{
    agy_app_data_dir, agy_extension_dir, bounded, build_diacritic_regex_pattern,
    find_chrome_executable, find_chrome_profiles_with_extension, find_edge_executable,
    hub_state_file_path, is_extension_installed_in_chrome_profile, AGY_EXTENSION_ID,
    AGY_EXTENSION_ORIGIN, AGY_NATIVE_HOST_NAME, DEFAULT_BANNER_CAPTION,
};
