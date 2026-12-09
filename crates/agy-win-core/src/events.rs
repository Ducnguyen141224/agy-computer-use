use crate::args::trim_ellipsis;
use crate::filters::contains_ignore_case;
use crate::native::{
    current_session_id, current_user_sid, interactive_desktop, is_cloaked, is_window_visible,
    process_name, process_session_id, process_started_ticks, process_user_sid, processes_by_name,
    root_ancestor, window_text,
};
use crate::uia::{control_type_role_name, UiaContext, UiaElem};
use agy_protocol::{AgyError, AgyResult};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use windows::Win32::System::Com::{
    CoInitializeEx, CoUninitialize, COINIT_MULTITHREADED, SAFEARRAY,
};
use windows::Win32::UI::Accessibility::{
    IUIAutomationElement, IUIAutomationEventHandler, IUIAutomationEventHandler_Impl,
    IUIAutomationFocusChangedEventHandler, IUIAutomationFocusChangedEventHandler_Impl,
    IUIAutomationStructureChangedEventHandler, IUIAutomationStructureChangedEventHandler_Impl,
    StructureChangeType, TreeScope_Element, TreeScope_Subtree, UIA_RuntimeIdPropertyId,
    UIA_Window_WindowClosedEventId, UIA_Window_WindowOpenedEventId, UIA_EVENT_ID,
};

#[derive(Default)]
pub struct WatchSharedState {
    pub events: VecDeque<Value>,
    pub failure: Option<String>,
}

impl WatchSharedState {
    pub fn push_event(&mut self, ev: Value) {
        while self.events.len() >= 20 {
            self.events.pop_front();
        }
        self.events.push_back(ev);
    }
}

pub struct ActiveWatch {
    pub kind: String,
    pub created: Instant,
    pub shared: Arc<Mutex<WatchSharedState>>,
    stop_tx: Option<Sender<()>>,
    worker: Option<JoinHandle<()>>,
}

impl ActiveWatch {
    pub fn new(
        kind: String,
        shared: Arc<Mutex<WatchSharedState>>,
        stop_tx: Sender<()>,
        worker: JoinHandle<()>,
    ) -> Self {
        Self {
            kind,
            created: Instant::now(),
            shared,
            stop_tx: Some(stop_tx),
            worker: Some(worker),
        }
    }

    pub fn stop_and_cleanup(&mut self) {
        if let Some(tx) = self.stop_tx.take() {
            let _ = tx.send(());
        }
        // Detach or join quickly; never hang the dispatcher if a target provider is unresponsive.
        if let Some(handle) = self.worker.take() {
            let start = Instant::now();
            while !handle.is_finished() && start.elapsed() < Duration::from_millis(350) {
                thread::sleep(Duration::from_millis(10));
            }
            if handle.is_finished() {
                let _ = handle.join();
            }
        }
    }
}

impl Drop for ActiveWatch {
    fn drop(&mut self) {
        self.stop_and_cleanup();
    }
}

struct ComMtaGuard;
impl ComMtaGuard {
    fn init() -> Option<Self> {
        // SAFETY: Initializes MTA COM on a fresh worker thread owned solely by this watch.
        let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        if hr.is_ok() {
            Some(Self)
        } else {
            None
        }
    }
}
impl Drop for ComMtaGuard {
    fn drop(&mut self) {
        // SAFETY: Paired with `CoInitializeEx` on this worker thread.
        unsafe {
            CoUninitialize();
        }
    }
}

fn accept_uia_event_source(
    elem: &UiaElem,
    selected_hwnd: Option<isize>,
    query: Option<&str>,
) -> Option<(String, u32, &'static str)> {
    if let Some(target_hwnd) = selected_hwnd {
        // Walk native window ancestors through UIA parents up to depth 24
        let mut belongs = false;
        if let Ok(nh) = elem.native_window_handle() {
            if nh != 0 && root_ancestor(nh) == target_hwnd {
                belongs = true;
            }
        }
        if !belongs {
            // Try UIA ControlViewWalker parent chain on current thread's temporary walker if needed
            if let Ok(ctx) = UiaContext::new_on_sta() {
                let mut cur = Some(elem.clone());
                for _ in 0..24 {
                    let Some(c) = cur else { break };
                    if let Ok(nh) = c.native_window_handle() {
                        if nh != 0 && root_ancestor(nh) == target_hwnd {
                            belongs = true;
                            break;
                        }
                    }
                    cur = ctx.parent(&c);
                }
            }
        }
        if !belongs {
            return None;
        }
    }
    let name = elem.name().ok()?;
    if let Some(q) = query {
        if !contains_ignore_case(&name, q) {
            return None;
        }
    }
    let pid = elem.process_id().ok()?;
    let role = elem.role().ok()?;
    Some((trim_ellipsis(&name, 180), pid, role))
}

#[windows_core::implement(IUIAutomationEventHandler)]
struct WindowEventHandler {
    kind: String,
    selected_hwnd: Option<isize>,
    query: Option<String>,
    closed_sources: HashMap<String, Value>,
    shared: Arc<Mutex<WatchSharedState>>,
}

impl IUIAutomationEventHandler_Impl for WindowEventHandler_Impl {
    fn HandleAutomationEvent(
        &self,
        sender: Option<&IUIAutomationElement>,
        eventid: UIA_EVENT_ID,
    ) -> windows_core::Result<()> {
        let Some(raw_el) = sender else {
            return Ok(());
        };
        let elem = UiaElem(raw_el.clone());
        if self.kind == "window_closed" && eventid == UIA_Window_WindowClosedEventId {
            if let Ok(rid) = elem.cached_runtime_id() {
                if let Some(source) = self.closed_sources.get(&rid) {
                    if let Ok(mut guard) = self.shared.lock() {
                        guard.push_event(source.clone());
                    }
                    return Ok(());
                }
            }
        }
        if let Some((name, pid, role)) =
            accept_uia_event_source(&elem, self.selected_hwnd, self.query.as_deref())
        {
            if let Ok(mut guard) = self.shared.lock() {
                guard.push_event(json!({
                    "event": self.kind,
                    "name": name,
                    "pid": pid,
                    "role": role
                }));
            }
        }
        Ok(())
    }
}

#[windows_core::implement(IUIAutomationStructureChangedEventHandler)]
struct StructureEventHandler {
    selected_hwnd: Option<isize>,
    query: Option<String>,
    shared: Arc<Mutex<WatchSharedState>>,
}

impl IUIAutomationStructureChangedEventHandler_Impl for StructureEventHandler_Impl {
    fn HandleStructureChangedEvent(
        &self,
        sender: Option<&IUIAutomationElement>,
        _changetype: StructureChangeType,
        _runtimeid: *const SAFEARRAY,
    ) -> windows_core::Result<()> {
        let Some(raw_el) = sender else {
            return Ok(());
        };
        let elem = UiaElem(raw_el.clone());
        if let Some((name, pid, role)) =
            accept_uia_event_source(&elem, self.selected_hwnd, self.query.as_deref())
        {
            if let Ok(mut guard) = self.shared.lock() {
                guard.push_event(json!({
                    "event": "structure_changed",
                    "name": name,
                    "pid": pid,
                    "role": role
                }));
            }
        }
        Ok(())
    }
}

#[windows_core::implement(IUIAutomationFocusChangedEventHandler)]
struct FocusEventHandler {
    selected_hwnd: Option<isize>,
    query: Option<String>,
    shared: Arc<Mutex<WatchSharedState>>,
}

impl IUIAutomationFocusChangedEventHandler_Impl for FocusEventHandler_Impl {
    fn HandleFocusChangedEvent(
        &self,
        sender: Option<&IUIAutomationElement>,
    ) -> windows_core::Result<()> {
        let Some(raw_el) = sender else {
            return Ok(());
        };
        let elem = UiaElem(raw_el.clone());
        if let Some((name, pid, role)) =
            accept_uia_event_source(&elem, self.selected_hwnd, self.query.as_deref())
        {
            if let Ok(mut guard) = self.shared.lock() {
                guard.push_event(json!({
                    "event": "focus_changed",
                    "name": name,
                    "pid": pid,
                    "role": role
                }));
            }
        }
        Ok(())
    }
}

pub fn start_uia_event_watch(
    kind: &str,
    selected_hwnd: Option<isize>,
    query: Option<String>,
    closed_sources: HashMap<String, Value>,
) -> AgyResult<ActiveWatch> {
    let shared = Arc::new(Mutex::new(WatchSharedState::default()));
    let shared_worker = Arc::clone(&shared);
    let kind_owned = kind.to_string();
    let (stop_tx, stop_rx) = mpsc::channel::<()>();
    let (ready_tx, ready_rx) = mpsc::channel::<Result<(), String>>();

    let worker = thread::Builder::new()
        .name("agy-uia-event-watch".to_string())
        .spawn(move || {
            let Some(_com) = ComMtaGuard::init() else {
                let _ = ready_tx.send(Err(
                    "Could not initialize MTA COM for UIA event watch.".to_string()
                ));
                return;
            };
            let Ok(ctx) = UiaContext::new_on_sta() else {
                let _ = ready_tx.send(Err(
                    "Could not initialize UIA client for event watch.".to_string()
                ));
                return;
            };
            let root_res = match selected_hwnd {
                Some(h) => ctx.from_handle(h),
                None => ctx.root_element(),
            };
            let Ok(root) = root_res else {
                let _ = ready_tx.send(Err("Target window or UIA root is unavailable.".to_string()));
                return;
            };

            if kind_owned == "structure_changed" {
                let handler: IUIAutomationStructureChangedEventHandler = StructureEventHandler {
                    selected_hwnd,
                    query,
                    shared: shared_worker,
                }
                .into();
                // SAFETY: Valid `IUIAutomation` subscription on dedicated MTA thread.
                if let Err(e) = unsafe {
                    ctx.client.AddStructureChangedEventHandler(
                        &root.0,
                        TreeScope_Subtree,
                        None,
                        &handler,
                    )
                } {
                    let _ = ready_tx.send(Err(format!("UIA structure watch failed: {e}")));
                    return;
                }
                let _ = ready_tx.send(Ok(()));
                let _ = stop_rx.recv_timeout(Duration::from_secs(61));
                // SAFETY: Unregisters handler before COM uninitializes on this thread.
                unsafe {
                    let _ = ctx
                        .client
                        .RemoveStructureChangedEventHandler(&root.0, &handler);
                }
            } else if kind_owned == "focus_changed" {
                let handler: IUIAutomationFocusChangedEventHandler = FocusEventHandler {
                    selected_hwnd,
                    query,
                    shared: shared_worker,
                }
                .into();
                // SAFETY: Valid `IUIAutomation` focus subscription on dedicated MTA thread.
                if let Err(e) = unsafe { ctx.client.AddFocusChangedEventHandler(None, &handler) } {
                    let _ = ready_tx.send(Err(format!("UIA focus watch failed: {e}")));
                    return;
                }
                let _ = ready_tx.send(Ok(()));
                let _ = stop_rx.recv_timeout(Duration::from_secs(61));
                // SAFETY: Unregisters focus handler before COM uninitializes.
                unsafe {
                    let _ = ctx.client.RemoveFocusChangedEventHandler(&handler);
                }
            } else {
                let event_id = if kind_owned == "window_opened" {
                    UIA_Window_WindowOpenedEventId
                } else {
                    UIA_Window_WindowClosedEventId
                };
                let cache = unsafe { ctx.client.CreateCacheRequest() }.ok();
                if let Some(ref c) = cache {
                    // SAFETY: Configures RuntimeId caching so closed windows retain their ID.
                    unsafe {
                        let _ = c.SetTreeScope(TreeScope_Element);
                        let _ = c.AddProperty(UIA_RuntimeIdPropertyId);
                    }
                }
                let handler: IUIAutomationEventHandler = WindowEventHandler {
                    kind: kind_owned.clone(),
                    selected_hwnd,
                    query,
                    closed_sources,
                    shared: shared_worker,
                }
                .into();
                // SAFETY: Valid `IUIAutomation` event subscription on dedicated MTA thread.
                if let Err(e) = unsafe {
                    ctx.client.AddAutomationEventHandler(
                        event_id,
                        &root.0,
                        TreeScope_Subtree,
                        cache.as_ref(),
                        &handler,
                    )
                } {
                    let _ = ready_tx.send(Err(format!("UIA event watch failed: {e}")));
                    return;
                }
                let _ = ready_tx.send(Ok(()));
                let _ = stop_rx.recv_timeout(Duration::from_secs(61));
                // SAFETY: Unregisters handler before COM uninitializes.
                unsafe {
                    let _ = ctx
                        .client
                        .RemoveAutomationEventHandler(event_id, &root.0, &handler);
                }
            }
        })
        .map_err(|e| AgyError::new("EVENT_UNAVAILABLE", format!("Watch thread error: {e}")))?;

    match ready_rx.recv_timeout(Duration::from_millis(2500)) {
        Ok(Ok(())) => Ok(ActiveWatch::new(kind.to_string(), shared, stop_tx, worker)),
        Ok(Err(msg)) => {
            let _ = stop_tx.send(());
            Err(AgyError::new("EVENT_UNAVAILABLE", msg))
        }
        Err(_) => {
            let _ = stop_tx.send(());
            Err(AgyError::new(
                "EVENT_UNAVAILABLE",
                "Timed out arming UIA event subscription.",
            ))
        }
    }
}

pub fn start_process_watch(
    kind: &str,
    app: Option<String>,
    query: Option<String>,
    selected_pid_started: Option<(u32, i64)>,
) -> AgyResult<(ActiveWatch, Value)> {
    let shared = Arc::new(Mutex::new(WatchSharedState::default()));
    let shared_worker = Arc::clone(&shared);
    let kind_owned = kind.to_string();
    let kind_for_resp = kind.to_string();
    let session = current_session_id();
    let user_sid = current_user_sid();
    let (stop_tx, stop_rx) = mpsc::channel::<()>();

    let sample_processes = move |app_filter: Option<&str>,
                                 query_filter: Option<&str>,
                                 sel: Option<(u32, i64)>|
          -> HashMap<String, (u32, String)> {
        let mut found = HashMap::new();
        let pids: Vec<u32> = if let Some(app_name) = app_filter {
            processes_by_name(app_name)
        } else if let Some((pid, _)) = sel {
            vec![pid]
        } else {
            Vec::new()
        };
        for pid in pids {
            if process_session_id(pid) != Some(session) {
                continue;
            }
            let pname = process_name(pid);
            if pname == "unavailable" {
                continue;
            }
            if let Some(q) = query_filter {
                if !contains_ignore_case(&pname, q) {
                    continue;
                }
            }
            let Ok(started) = process_started_ticks(pid) else {
                continue;
            };
            if let Some((sel_pid, sel_started)) = sel {
                if pid != sel_pid || started != sel_started {
                    continue;
                }
            }
            if let Some(ref expected_sid) = user_sid {
                if process_user_sid(pid).as_deref() != Some(expected_sid.as_str()) {
                    continue;
                }
            }
            found.insert(format!("{pid}:{started}"), (pid, pname));
        }
        found
    };

    let initial = sample_processes(app.as_deref(), query.as_deref(), selected_pid_started);

    let worker = thread::Builder::new()
        .name("agy-process-watch".to_string())
        .spawn(move || {
            let mut tracked = initial;
            let created = Instant::now();
            loop {
                match stop_rx.recv_timeout(Duration::from_millis(150)) {
                    Ok(()) | Err(RecvTimeoutError::Disconnected) => break,
                    Err(RecvTimeoutError::Timeout) => {}
                }
                if created.elapsed() >= Duration::from_secs(60) {
                    break;
                }
                let current =
                    sample_processes(app.as_deref(), query.as_deref(), selected_pid_started);

                // Check exited processes
                let exited_keys: Vec<String> = tracked
                    .keys()
                    .filter(|k| !current.contains_key(*k))
                    .cloned()
                    .collect();
                for k in exited_keys {
                    if let Some((pid, _pname)) = tracked.remove(&k) {
                        if kind_owned == "app_terminated" {
                            if let Ok(mut guard) = shared_worker.lock() {
                                guard.push_event(json!({
                                    "event": "app_terminated",
                                    "pid": pid,
                                    "app": app.as_deref().unwrap_or("selected process"),
                                    "source": "sampled process generation",
                                    "note": "Observed lifecycle transition; processes shorter than the sampling interval may be missed."
                                }));
                            }
                        }
                    }
                }

                // Check newly launched processes
                if selected_pid_started.is_none() {
                    for (k, (pid, _pname)) in current {
                        if let std::collections::hash_map::Entry::Vacant(e) = tracked.entry(k) {
                            e.insert((pid, _pname));
                            if kind_owned == "app_launched" {
                                if let Ok(mut guard) = shared_worker.lock() {
                                    guard.push_event(json!({
                                        "event": "app_launched",
                                        "pid": pid,
                                        "app": app.as_deref().unwrap_or("selected process"),
                                        "source": "sampled process generation",
                                        "note": "Observed lifecycle transition; processes shorter than the sampling interval may be missed."
                                    }));
                                }
                            }
                        }
                    }
                }
            }
        })
        .map_err(|e| AgyError::new("EVENT_UNAVAILABLE", format!("Process watch failed: {e}")))?;

    let watch = ActiveWatch::new(kind_for_resp.clone(), shared, stop_tx, worker);
    let meta = json!({
        "event": kind_for_resp,
        "expires_in_ms": 60000,
        "armed": true,
        "source": "same-user process generations sampled every 150 ms",
        "fallback_reason": "standard desktop integrity; kernel process trace is not requested",
        "note": "Termination checks pin the process generation. A process born and exited entirely between start samples may be missed."
    });
    Ok((watch, meta))
}

#[derive(Debug, Clone)]
pub struct SurfaceSampleItem {
    pub key: String,
    pub kind: String,
    pub pid: u32,
    pub hwnd: isize,
    pub name: String,
}

pub fn start_surface_watch<F>(kind: &str, mut sampler: F) -> AgyResult<(ActiveWatch, Value)>
where
    F: FnMut(&UiaContext) -> (Vec<SurfaceSampleItem>, bool) + Send + 'static,
{
    let shared = Arc::new(Mutex::new(WatchSharedState::default()));
    let shared_worker = Arc::clone(&shared);
    let kind_owned = kind.to_string();
    let kind_for_resp = kind.to_string();
    let (stop_tx, stop_rx) = mpsc::channel::<()>();
    let (ready_tx, ready_rx) = mpsc::channel::<Result<(), String>>();

    let worker = thread::Builder::new()
        .name("agy-surface-watch".to_string())
        .spawn(move || {
            let Some(_com) = ComMtaGuard::init() else {
                let _ = ready_tx.send(Err("Surface watch could not initialize COM.".to_string()));
                return;
            };
            let Ok(ctx) = UiaContext::new_on_sta() else {
                let _ = ready_tx.send(Err("Surface watch could not initialize UIA.".to_string()));
                return;
            };
            let mut previous = sampler(&ctx);
            if !previous.1 {
                let msg = "Initial surface scope was incomplete; transitions cannot be proved. Narrow the window/surface filter.".to_string();
                if let Ok(mut g) = shared_worker.lock() {
                    g.failure = Some(msg.clone());
                }
                let _ = ready_tx.send(Err(msg));
                return;
            }
            let _ = ready_tx.send(Ok(()));

            let created = Instant::now();
            loop {
                match stop_rx.recv_timeout(Duration::from_millis(150)) {
                    Ok(()) | Err(RecvTimeoutError::Disconnected) => break,
                    Err(RecvTimeoutError::Timeout) => {}
                }
                if created.elapsed() >= Duration::from_secs(60) {
                    break;
                }
                if !interactive_desktop() {
                    if let Ok(mut g) = shared_worker.lock() {
                        g.failure = Some("Interactive desktop became unavailable.".to_string());
                    }
                    return;
                }
                let current = sampler(&ctx);
                let before: HashSet<&str> =
                    previous.0.iter().map(|i| i.key.as_str()).collect();
                let after: HashSet<&str> = current.0.iter().map(|i| i.key.as_str()).collect();

                if kind_owned == "surface_appeared" {
                    for item in current.0.iter().filter(|i| !before.contains(i.key.as_str())) {
                        if let Ok(mut g) = shared_worker.lock() {
                            g.push_event(json!({
                                "event": "surface_appeared",
                                "kind": item.kind,
                                "name": item.name,
                                "pid": item.pid,
                                "source": "UIA surface snapshot transition",
                                "note": "List surfaces again to obtain current guarded refs."
                            }));
                        }
                    }
                } else if current.1 {
                    for item in previous.0.iter().filter(|i| !after.contains(i.key.as_str())) {
                        if let Ok(mut g) = shared_worker.lock() {
                            g.push_event(json!({
                                "event": "surface_dismissed",
                                "kind": item.kind,
                                "name": item.name,
                                "pid": item.pid,
                                "source": "UIA surface snapshot transition",
                                "note": "List surfaces again to obtain current guarded refs."
                            }));
                        }
                    }
                }

                if current.1 {
                    previous = current;
                }
            }
        })
        .map_err(|e| AgyError::new("EVENT_UNAVAILABLE", format!("Surface watch failed: {e}")))?;

    match ready_rx.recv_timeout(Duration::from_millis(2500)) {
        Ok(Ok(())) => {
            let watch = ActiveWatch::new(kind_for_resp.clone(), shared, stop_tx, worker);
            let meta = json!({
                "event": kind_for_resp,
                "expires_in_ms": 60000,
                "armed": true,
                "source": "bounded UIA surface snapshots every 150 ms",
                "note": "Only observed transitions count. A surface that appears and disappears entirely between samples can be missed."
            });
            Ok((watch, meta))
        }
        Ok(Err(msg)) => {
            let _ = stop_tx.send(());
            Err(AgyError::new("EVENT_UNAVAILABLE", msg))
        }
        Err(_) => {
            let _ = stop_tx.send(());
            Err(AgyError::new(
                "EVENT_UNAVAILABLE",
                "Surface watch could not establish its initial baseline.",
            ))
        }
    }
}

pub fn build_closed_window_sources(
    ctx: &UiaContext,
    all_hwnds: &[isize],
    selected_hwnd: Option<isize>,
    query: Option<&str>,
) -> HashMap<String, Value> {
    let mut closed_sources = HashMap::new();
    for &hwnd in all_hwnds {
        if let Some(sel) = selected_hwnd {
            if hwnd != sel {
                continue;
            }
        } else if !is_window_visible(hwnd) || is_cloaked(hwnd) {
            continue;
        }
        if let Some(q) = query {
            let title = window_text(hwnd);
            if !contains_ignore_case(&title, q) {
                continue;
            }
        }
        if let Ok(elem) = ctx.from_handle(hwnd) {
            if let Ok(rid) = elem.runtime_id() {
                let name = elem.name().unwrap_or_default();
                if let Some(q) = query {
                    if !contains_ignore_case(&name, q) {
                        continue;
                    }
                }
                let pid = elem.process_id().unwrap_or(0);
                let _ = control_type_role_name; // used via role() elsewhere
                closed_sources.insert(
                    rid,
                    json!({
                        "event": "window_closed",
                        "name": trim_ellipsis(&name, 180),
                        "pid": pid
                    }),
                );
            }
        }
    }
    closed_sources
}
