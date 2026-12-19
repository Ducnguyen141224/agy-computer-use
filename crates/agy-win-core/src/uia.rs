use crate::native::{hwnd_from_isize, FloatRect};
use agy_protocol::{AgyError, AgyResult};
use std::ffi::c_void;
use windows::core::{Interface, BSTR, HRESULT, VARIANT};
use windows::Win32::Foundation::POINT;
use windows::Win32::System::Com::{CoCreateInstance, CLSCTX_INPROC_SERVER, SAFEARRAY};
use windows::Win32::System::Ole::{
    SafeArrayAccessData, SafeArrayDestroy, SafeArrayGetLBound, SafeArrayGetUBound,
    SafeArrayUnaccessData,
};
use windows::Win32::System::Variant::{VT_BOOL, VT_BSTR, VT_I4, VT_UI4};
use windows::Win32::UI::Accessibility::{
    AccessibleObjectFromPoint, AutomationElementMode_Full, CUIAutomation8, ExpandCollapseState,
    ExpandCollapseState_Collapsed, ExpandCollapseState_Expanded, ExpandCollapseState_LeafNode,
    ExpandCollapseState_PartiallyExpanded, IAccessible, IUIAutomation, IUIAutomation2,
    IUIAutomationCacheRequest, IUIAutomationCondition, IUIAutomationElement,
    IUIAutomationElementArray,
    IUIAutomationExpandCollapsePattern, IUIAutomationInvokePattern, IUIAutomationRangeValuePattern,
    IUIAutomationScrollItemPattern, IUIAutomationScrollPattern, IUIAutomationSelectionItemPattern,
    IUIAutomationSelectionPattern, IUIAutomationTextPattern, IUIAutomationTextRange,
    IUIAutomationTogglePattern, IUIAutomationTreeWalker, IUIAutomationValuePattern,
    IUIAutomationWindowPattern, ScrollAmount, TextPatternRangeEndpoint_End,
    TextPatternRangeEndpoint_Start, TextUnit_Character, ToggleState, ToggleState_Indeterminate,
    ToggleState_Off, ToggleState_On, TreeScope, TreeScope_Children, TreeScope_Descendants,
    TreeScope_Element, TreeScope_Subtree, UIA_AutomationIdPropertyId,
    UIA_BoundingRectanglePropertyId, UIA_ClassNamePropertyId, UIA_ControlTypePropertyId,
    UIA_ExpandCollapsePatternId, UIA_InvokePatternId, UIA_IsEnabledPropertyId,
    UIA_IsOffscreenPropertyId, UIA_IsPasswordPropertyId, UIA_NamePropertyId,
    UIA_NativeWindowHandlePropertyId, UIA_ProcessIdPropertyId, UIA_RangeValuePatternId,
    UIA_RuntimeIdPropertyId, UIA_ScrollItemPatternId, UIA_ScrollPatternId,
    UIA_SelectionItemPatternId, UIA_SelectionPatternId, UIA_TextPatternId, UIA_TogglePatternId,
    UIA_ValuePatternId, UIA_WindowPatternId, UIA_PATTERN_ID, UIA_PROPERTY_ID,
};

pub const UIA_E_ELEMENTNOTAVAILABLE_HR: i32 = 0x8004_0201u32 as i32;
pub const UIA_E_NOTSUPPORTED_HR: i32 = 0x8004_0204u32 as i32;
pub const E_NOINTERFACE_HR: i32 = 0x8000_4002u32 as i32;

// ControlType IDs matching UIA3 constants
pub const CT_BUTTON: i32 = 50000;
pub const CT_CALENDAR: i32 = 50001;
pub const CT_CHECKBOX: i32 = 50002;
pub const CT_COMBOBOX: i32 = 50003;
pub const CT_EDIT: i32 = 50004;
pub const CT_HYPERLINK: i32 = 50005;
pub const CT_IMAGE: i32 = 50006;
pub const CT_LISTITEM: i32 = 50007;
pub const CT_LIST: i32 = 50008;
pub const CT_MENU: i32 = 50009;
pub const CT_MENUBAR: i32 = 50010;
pub const CT_MENUITEM: i32 = 50011;
pub const CT_PROGRESSBAR: i32 = 50012;
pub const CT_RADIOBUTTON: i32 = 50013;
pub const CT_SCROLLBAR: i32 = 50014;
pub const CT_SLIDER: i32 = 50015;
pub const CT_SPINNER: i32 = 50016;
pub const CT_STATUSBAR: i32 = 50017;
pub const CT_TAB: i32 = 50018;
pub const CT_TABITEM: i32 = 50019;
pub const CT_TEXT: i32 = 50020;
pub const CT_TOOLBAR: i32 = 50021;
pub const CT_TOOLTIP: i32 = 50022;
pub const CT_TREE: i32 = 50023;
pub const CT_TREEITEM: i32 = 50024;
pub const CT_CUSTOM: i32 = 50025;
pub const CT_GROUP: i32 = 50026;
pub const CT_THUMB: i32 = 50027;
pub const CT_DATAGRID: i32 = 50028;
pub const CT_DATAITEM: i32 = 50029;
pub const CT_DOCUMENT: i32 = 50030;
pub const CT_SPLITBUTTON: i32 = 50031;
pub const CT_WINDOW: i32 = 50032;
pub const CT_PANE: i32 = 50033;
pub const CT_HEADER: i32 = 50034;
pub const CT_HEADERITEM: i32 = 50035;
pub const CT_TABLE: i32 = 50036;
pub const CT_TITLEBAR: i32 = 50037;
pub const CT_SEPARATOR: i32 = 50038;

pub fn control_type_role_name(control_type_id: i32) -> &'static str {
    match control_type_id {
        CT_BUTTON => "button",
        CT_CALENDAR => "calendar",
        CT_CHECKBOX => "checkbox",
        CT_COMBOBOX => "combobox",
        CT_EDIT => "edit",
        CT_HYPERLINK => "hyperlink",
        CT_IMAGE => "image",
        CT_LISTITEM => "listitem",
        CT_LIST => "list",
        CT_MENU => "menu",
        CT_MENUBAR => "menubar",
        CT_MENUITEM => "menuitem",
        CT_PROGRESSBAR => "progressbar",
        CT_RADIOBUTTON => "radiobutton",
        CT_SCROLLBAR => "scrollbar",
        CT_SLIDER => "slider",
        CT_SPINNER => "spinner",
        CT_STATUSBAR => "statusbar",
        CT_TAB => "tab",
        CT_TABITEM => "tabitem",
        CT_TEXT => "text",
        CT_TOOLBAR => "toolbar",
        CT_TOOLTIP => "tooltip",
        CT_TREE => "tree",
        CT_TREEITEM => "treeitem",
        CT_CUSTOM => "custom",
        CT_GROUP => "group",
        CT_THUMB => "thumb",
        CT_DATAGRID => "datagrid",
        CT_DATAITEM => "dataitem",
        CT_DOCUMENT => "document",
        CT_SPLITBUTTON => "splitbutton",
        CT_WINDOW => "window",
        CT_PANE => "pane",
        CT_HEADER => "header",
        CT_HEADERITEM => "headeritem",
        CT_TABLE => "table",
        CT_TITLEBAR => "titlebar",
        CT_SEPARATOR => "separator",
        _ => "custom",
    }
}

/// Exact mapping for `DesktopService.ControlTypeRoleName` (used in `previous.role` on `STALE_REF`).
pub fn stale_ref_role_name(control_type_id: i32) -> &'static str {
    match control_type_id {
        50000 => "button",
        50001 => "calendar",
        50002 => "checkbox",
        50003 => "combobox",
        50004 => "edit",
        50005 => "hyperlink",
        50006 => "image",
        50007 => "listitem",
        50008 => "list",
        50009 => "menu",
        50010 => "menubar",
        50011 => "menuitem",
        50012 => "progressbar",
        50013 => "radiobutton",
        50014 => "scrollbar",
        50015 => "slider",
        50016 => "spinner",
        50017 => "statusbar",
        50018 => "tab",
        50019 => "tabitem",
        50020 => "text",
        50021 => "toolbar",
        50022 => "tooltip",
        50023 => "tree",
        50024 => "treeitem",
        50025 => "custom",
        50026 => "group",
        50028 => "datagrid",
        50029 => "dataitem",
        50030 => "document",
        50032 => "window",
        50033 => "pane",
        _ => "control",
    }
}

pub fn is_interactive_control_type(control_type_id: i32) -> bool {
    matches!(
        control_type_id,
        CT_BUTTON
            | CT_EDIT
            | CT_CHECKBOX
            | CT_COMBOBOX
            | CT_LISTITEM
            | CT_MENUITEM
            | CT_RADIOBUTTON
            | CT_TABITEM
            | CT_TREEITEM
            | CT_HYPERLINK
            | CT_SLIDER
            | CT_SPINNER
            | CT_DATAITEM
            | CT_SCROLLBAR
    )
}

#[derive(Debug, Clone)]
pub enum UiaError {
    ElementNotAvailable,
    Com(HRESULT),
}

impl From<windows::core::Error> for UiaError {
    fn from(err: windows::core::Error) -> Self {
        if err.code().0 == UIA_E_ELEMENTNOTAVAILABLE_HR {
            Self::ElementNotAvailable
        } else {
            Self::Com(err.code())
        }
    }
}

impl UiaError {
    pub fn into_agy_error(self, delivery: &str) -> AgyError {
        AgyError::with_details(
            "STALE_REF",
            "The control is no longer available. Observe again; do not repeat an action without checking its effect.",
            serde_json::json!({
                "delivery": delivery,
                "retry": "observe_first"
            }),
        )
    }
}

pub type UiaResult<T> = Result<T, UiaError>;

#[derive(Debug, Clone)]
pub struct CachedSnapshot {
    pub runtime_id: String,
    pub control_type_id: i32,
    pub role: &'static str,
    pub name: String,
    pub automation_id: String,
    pub process_id: u32,
    pub native_window_handle: isize,
    pub is_enabled: bool,
    pub is_offscreen: bool,
    pub is_password: bool,
    pub bounding_rect: FloatRect,
}

pub struct UiaContext {
    pub client: IUIAutomation,
    pub cache_request: IUIAutomationCacheRequest,
    pub children_cache_request: IUIAutomationCacheRequest,
    pub walker: IUIAutomationTreeWalker,
}

static UIA_INIT_GATE: std::sync::Mutex<()> = std::sync::Mutex::new(());

impl UiaContext {
    /// Instantiates `CUIAutomation8` (`IUIAutomation` / `IUIAutomation2`) on the current STA COM thread
    /// with non-focus-stealing and bounded timeout tuning plus batched subtree `CacheRequest`.
    pub fn new_on_sta() -> AgyResult<Self> {
        let _init_guard = UIA_INIT_GATE
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        // SAFETY: Caller has initialized STA COM on this thread via `CoInitializeEx`.
        let client: IUIAutomation =
            unsafe { CoCreateInstance(&CUIAutomation8, None, CLSCTX_INPROC_SERVER) }.map_err(
                |e| {
                    AgyError::new(
                        "UI_THREAD_ERROR",
                        format!("Failed to initialize UIA3 CUIAutomation8: {e}"),
                    )
                },
            )?;
        // SAFETY: Best-effort `IUIAutomation2` tuning avoids stealing focus from background windows
        // and prevents COM calls against hung target apps from stalling indefinitely.
        if let Ok(uia2) = client.cast::<IUIAutomation2>() {
            unsafe {
                let _ = uia2.SetAutoSetFocus(false);
                let _ = uia2.SetConnectionTimeout(4000);
                let _ = uia2.SetTransactionTimeout(4000);
            }
        }
        // SAFETY: Valid `IUIAutomation` instance on STA thread.
        let cache_request = unsafe { client.CreateCacheRequest() }.map_err(|e| {
            AgyError::new(
                "UI_THREAD_ERROR",
                format!("Failed to create UIA cache request: {e}"),
            )
        })?;
        let children_cache_request = unsafe { client.CreateCacheRequest() }.map_err(|e| {
            AgyError::new(
                "UI_THREAD_ERROR",
                format!("Failed to create UIA children cache request: {e}"),
            )
        })?;
        let cached_props = [
            UIA_RuntimeIdPropertyId,
            UIA_NamePropertyId,
            UIA_ControlTypePropertyId,
            UIA_AutomationIdPropertyId,
            UIA_ProcessIdPropertyId,
            UIA_IsEnabledPropertyId,
            UIA_IsOffscreenPropertyId,
            UIA_IsPasswordPropertyId,
            UIA_NativeWindowHandlePropertyId,
            UIA_BoundingRectanglePropertyId,
        ];
        // SAFETY: Configures standard element & batched element+children cache properties.
        unsafe {
            let _ = cache_request.SetTreeScope(TreeScope_Element);
            let _ = cache_request.SetAutomationElementMode(AutomationElementMode_Full);
            for prop in cached_props {
                let _ = cache_request.AddProperty(prop);
            }

            let _ = children_cache_request
                .SetTreeScope(TreeScope(TreeScope_Element.0 | TreeScope_Children.0));
            let _ = children_cache_request.SetAutomationElementMode(AutomationElementMode_Full);
            if let Ok(cv_cond) = client.ControlViewCondition() {
                let _ = children_cache_request.SetTreeFilter(&cv_cond);
            }
            for prop in cached_props {
                let _ = children_cache_request.AddProperty(prop);
            }
        }
        // SAFETY: Retrieves `ControlViewWalker` from `IUIAutomation`.
        let walker = unsafe { client.ControlViewWalker() }.map_err(|e| {
            AgyError::new(
                "UI_THREAD_ERROR",
                format!("Failed to obtain UIA ControlViewWalker: {e}"),
            )
        })?;
        Ok(Self {
            client,
            cache_request,
            children_cache_request,
            walker,
        })
    }

    pub fn root_element(&self) -> UiaResult<UiaElem> {
        // SAFETY: Valid STA `IUIAutomation` call.
        Ok(UiaElem(unsafe { self.client.GetRootElement()? }))
    }

    pub fn focused_element(&self) -> Option<UiaElem> {
        // SAFETY: Valid STA `IUIAutomation` call.
        unsafe { self.client.GetFocusedElement().ok().map(UiaElem) }
    }

    pub fn from_handle(&self, hwnd: isize) -> UiaResult<UiaElem> {
        // SAFETY: Valid HWND passed to `ElementFromHandle`.
        Ok(UiaElem(unsafe {
            self.client.ElementFromHandle(hwnd_from_isize(hwnd))?
        }))
    }

    pub fn from_handle_cached(&self, hwnd: isize) -> UiaResult<UiaElem> {
        // SAFETY: Valid HWND and `cache_request` passed to `ElementFromHandleBuildCache`.
        Ok(UiaElem(unsafe {
            self.client
                .ElementFromHandleBuildCache(hwnd_from_isize(hwnd), &self.cache_request)?
        }))
    }

    pub fn from_handle_children_cached(&self, hwnd: isize) -> UiaResult<UiaElem> {
        // SAFETY: Valid HWND and `children_cache_request` fetch root + direct children in one RPC.
        Ok(UiaElem(unsafe {
            self.client
                .ElementFromHandleBuildCache(hwnd_from_isize(hwnd), &self.children_cache_request)?
        }))
    }

    pub fn from_point(&self, x: i32, y: i32) -> UiaResult<UiaElem> {
        // SAFETY: Valid screen coordinates passed to `ElementFromPoint`.
        Ok(UiaElem(unsafe {
            self.client.ElementFromPoint(POINT { x, y })?
        }))
    }

    pub fn parent(&self, elem: &UiaElem) -> Option<UiaElem> {
        // SAFETY: Valid STA `IUIAutomationTreeWalker` parent lookup.
        unsafe { self.walker.GetParentElement(&elem.0).ok().map(UiaElem) }
    }

    pub fn first_child(&self, elem: &UiaElem) -> UiaResult<Option<UiaElem>> {
        // SAFETY: Valid STA `IUIAutomationTreeWalker` child lookup; null pointer comes back as empty interface or `Ok`.
        match unsafe { self.walker.GetFirstChildElement(&elem.0) } {
            Ok(el) => Ok(Some(UiaElem(el))),
            Err(e) if e.code().0 == 0 => Ok(None),
            Err(e) if e.code().0 == UIA_E_ELEMENTNOTAVAILABLE_HR => {
                Err(UiaError::ElementNotAvailable)
            }
            Err(_) => Ok(None),
        }
    }

    pub fn next_sibling(&self, elem: &UiaElem) -> UiaResult<Option<UiaElem>> {
        // SAFETY: Valid STA `IUIAutomationTreeWalker` sibling lookup.
        match unsafe { self.walker.GetNextSiblingElement(&elem.0) } {
            Ok(el) => Ok(Some(UiaElem(el))),
            Err(e) if e.code().0 == 0 => Ok(None),
            Err(e) if e.code().0 == UIA_E_ELEMENTNOTAVAILABLE_HR => {
                Err(UiaError::ElementNotAvailable)
            }
            Err(_) => Ok(None),
        }
    }

    pub fn first_child_cached(&self, elem: &UiaElem) -> UiaResult<Option<UiaElem>> {
        // SAFETY: Valid STA `IUIAutomationTreeWalker` cached child lookup.
        match unsafe {
            self.walker
                .GetFirstChildElementBuildCache(&elem.0, &self.cache_request)
        } {
            Ok(el) => Ok(Some(UiaElem(el))),
            Err(e) if e.code().0 == 0 => Ok(None),
            Err(e) if e.code().0 == UIA_E_ELEMENTNOTAVAILABLE_HR => {
                Err(UiaError::ElementNotAvailable)
            }
            Err(_) => Ok(None),
        }
    }

    pub fn next_sibling_cached(&self, elem: &UiaElem) -> UiaResult<Option<UiaElem>> {
        // SAFETY: Valid STA `IUIAutomationTreeWalker` cached sibling lookup.
        match unsafe {
            self.walker
                .GetNextSiblingElementBuildCache(&elem.0, &self.cache_request)
        } {
            Ok(el) => Ok(Some(UiaElem(el))),
            Err(e) if e.code().0 == 0 => Ok(None),
            Err(e) if e.code().0 == UIA_E_ELEMENTNOTAVAILABLE_HR => {
                Err(UiaError::ElementNotAvailable)
            }
            Err(_) => Ok(None),
        }
    }

    pub fn true_condition(&self) -> UiaResult<IUIAutomationCondition> {
        // SAFETY: Standard UIA true condition creation.
        Ok(unsafe { self.client.CreateTrueCondition()? })
    }

    pub fn string_prop_condition(
        &self,
        prop: UIA_PROPERTY_ID,
        val: &str,
    ) -> UiaResult<IUIAutomationCondition> {
        let var = VARIANT::from(BSTR::from(val));
        // SAFETY: `var` is a valid `VT_BSTR` `VARIANT` owned and cleared automatically on drop.
        Ok(unsafe { self.client.CreatePropertyCondition(prop, &var)? })
    }

    pub fn i32_prop_condition(
        &self,
        prop: UIA_PROPERTY_ID,
        val: i32,
    ) -> UiaResult<IUIAutomationCondition> {
        let var = VARIANT::from(val);
        // SAFETY: POD `VT_I4` `VARIANT`.
        Ok(unsafe { self.client.CreatePropertyCondition(prop, &var)? })
    }

    pub fn bool_prop_condition(
        &self,
        prop: UIA_PROPERTY_ID,
        val: bool,
    ) -> UiaResult<IUIAutomationCondition> {
        let var = VARIANT::from(val);
        // SAFETY: POD `VT_BOOL` `VARIANT`.
        Ok(unsafe { self.client.CreatePropertyCondition(prop, &var)? })
    }

    pub fn and_condition(
        &self,
        c1: &IUIAutomationCondition,
        c2: &IUIAutomationCondition,
    ) -> UiaResult<IUIAutomationCondition> {
        // SAFETY: Combines two valid UIA conditions.
        Ok(unsafe { self.client.CreateAndCondition(c1, c2)? })
    }
}

fn safearray_i32_to_vec_and_destroy(psa: *mut SAFEARRAY) -> Vec<i32> {
    if psa.is_null() {
        return Vec::new();
    }
    // SAFETY: `psa` is a newly returned `SAFEARRAY` of 32-bit integers owned by caller; we read bounds, copy elements, and call `SafeArrayDestroy`.
    let out = unsafe {
        let lbound = SafeArrayGetLBound(psa, 1).unwrap_or(0);
        let ubound = SafeArrayGetUBound(psa, 1).unwrap_or(-1);
        if ubound < lbound {
            Vec::new()
        } else {
            let len = (ubound - lbound + 1) as usize;
            let mut raw_ptr: *mut c_void = std::ptr::null_mut();
            if SafeArrayAccessData(psa, &mut raw_ptr).is_ok() && !raw_ptr.is_null() {
                let slice = std::slice::from_raw_parts(raw_ptr.cast::<i32>(), len);
                let vec = slice.to_vec();
                let _ = SafeArrayUnaccessData(psa);
                vec
            } else {
                Vec::new()
            }
        }
    };
    // SAFETY: Destroys `SAFEARRAY` returned by COM method (`GetRuntimeId`).
    unsafe {
        let _ = SafeArrayDestroy(psa);
    }
    out
}

pub fn format_runtime_id(ids: &[i32]) -> String {
    ids.iter().map(i32::to_string).collect::<Vec<_>>().join(".")
}

fn elem_array_to_vec(arr: IUIAutomationElementArray) -> Vec<UiaElem> {
    // SAFETY: `Length` and `GetElement` on a valid `IUIAutomationElementArray`.
    let len = unsafe { arr.Length().unwrap_or(0) };
    let mut out = Vec::with_capacity(len.max(0) as usize);
    for idx in 0..len {
        if let Ok(el) = unsafe { arr.GetElement(idx) } {
            out.push(UiaElem(el));
        }
    }
    out
}

#[derive(Clone)]
pub struct UiaElem(pub IUIAutomationElement);

impl UiaElem {
    pub fn build_updated_cache(&self, ctx: &UiaContext) -> UiaResult<Self> {
        // SAFETY: Valid COM element + cache request on STA thread.
        Ok(Self(unsafe {
            self.0.BuildUpdatedCache(&ctx.cache_request)?
        }))
    }

    pub fn build_children_cache(&self, ctx: &UiaContext) -> UiaResult<Self> {
        // SAFETY: Fetches element and all direct ControlView children with cached properties in one COM RPC.
        Ok(Self(unsafe {
            self.0.BuildUpdatedCache(&ctx.children_cache_request)?
        }))
    }

    pub fn cached_children(&self) -> UiaResult<Vec<Self>> {
        // SAFETY: Valid element previously fetched with `children_cache_request`.
        match unsafe { self.0.GetCachedChildren() } {
            Ok(arr) => Ok(elem_array_to_vec(arr)),
            Err(e) if e.code().0 == 0 => Ok(Vec::new()),
            Err(e) if e.code().0 == UIA_E_ELEMENTNOTAVAILABLE_HR => {
                Err(UiaError::ElementNotAvailable)
            }
            Err(e) => Err(e.into()),
        }
    }

    pub fn runtime_id(&self) -> UiaResult<String> {
        // SAFETY: `GetRuntimeId` returns an owned `*mut SAFEARRAY` of `i32` which we destroy immediately.
        let psa = unsafe { self.0.GetRuntimeId()? };
        let ids = safearray_i32_to_vec_and_destroy(psa);
        Ok(format_runtime_id(&ids))
    }

    pub fn read_cached(&self) -> UiaResult<CachedSnapshot> {
        // SAFETY: Element was created or updated with `ctx.cache_request` caching all 10 properties.
        unsafe {
            let control_type_id = self.0.CachedControlType()?.0;
            let bounds = self.0.CachedBoundingRectangle()?;
            let name = self
                .0
                .CachedName()
                .map(|b| b.to_string())
                .unwrap_or_default();
            let automation_id = self
                .0
                .CachedAutomationId()
                .map(|b| b.to_string())
                .unwrap_or_default();
            let process_id = self.0.CachedProcessId().unwrap_or(0) as u32;
            let native_window_handle = self
                .0
                .CachedNativeWindowHandle()
                .map(|h| h.0 as isize)
                .unwrap_or(0);
            let is_enabled = self
                .0
                .CachedIsEnabled()
                .map(|b| b.as_bool())
                .unwrap_or(false);
            let is_offscreen = self
                .0
                .CachedIsOffscreen()
                .map(|b| b.as_bool())
                .unwrap_or(false);
            let is_password = self
                .0
                .CachedIsPassword()
                .map(|b| b.as_bool())
                .unwrap_or(false);

            // Read cached runtime ID from SAFEARRAY variant if available, else live GetRuntimeId
            let runtime_id = self
                .cached_runtime_id()
                .or_else(|_| self.runtime_id())
                .unwrap_or_default();

            let w = (bounds.right - bounds.left).max(0) as f64;
            let h = (bounds.bottom - bounds.top).max(0) as f64;

            Ok(CachedSnapshot {
                runtime_id,
                control_type_id,
                role: control_type_role_name(control_type_id),
                name,
                automation_id,
                process_id,
                native_window_handle,
                is_enabled,
                is_offscreen,
                is_password,
                bounding_rect: FloatRect {
                    x: bounds.left as f64,
                    y: bounds.top as f64,
                    width: w,
                    height: h,
                },
            })
        }
    }

    pub fn cached_runtime_id(&self) -> UiaResult<String> {
        // SAFETY: `GetCachedPropertyValue` returns an owned `VARIANT` which drops via `VariantClear`.
        unsafe {
            let var = self.0.GetCachedPropertyValue(UIA_RuntimeIdPropertyId)?;
            let raw = &var.as_raw().Anonymous.Anonymous;
            // VT_ARRAY (0x2000) | VT_I4 (3) = 0x2003
            if raw.vt == 0x2003 && !raw.Anonymous.parray.is_null() {
                let psa = raw.Anonymous.parray.cast::<SAFEARRAY>();
                let lbound = SafeArrayGetLBound(psa, 1).unwrap_or(0);
                let ubound = SafeArrayGetUBound(psa, 1).unwrap_or(-1);
                if ubound >= lbound {
                    let len = (ubound - lbound + 1) as usize;
                    let mut ptr: *mut c_void = std::ptr::null_mut();
                    if SafeArrayAccessData(psa, &mut ptr).is_ok() && !ptr.is_null() {
                        let slice = std::slice::from_raw_parts(ptr.cast::<i32>(), len);
                        let formatted = format_runtime_id(slice);
                        let _ = SafeArrayUnaccessData(psa);
                        if !formatted.is_empty() {
                            return Ok(formatted);
                        }
                    }
                }
            }
        }
        self.runtime_id()
    }

    pub fn name(&self) -> UiaResult<String> {
        // SAFETY: Valid STA `IUIAutomationElement` property read.
        Ok(unsafe { self.0.CurrentName()?.to_string() })
    }

    pub fn automation_id(&self) -> UiaResult<String> {
        // SAFETY: Valid STA `IUIAutomationElement` property read.
        Ok(unsafe { self.0.CurrentAutomationId()?.to_string() })
    }

    pub fn class_name(&self) -> UiaResult<String> {
        // SAFETY: Valid STA `IUIAutomationElement` property read.
        Ok(unsafe { self.0.CurrentClassName()?.to_string() })
    }

    pub fn help_text(&self) -> UiaResult<String> {
        // SAFETY: Valid STA `IUIAutomationElement` property read.
        Ok(unsafe { self.0.CurrentHelpText()?.to_string() })
    }

    pub fn process_id(&self) -> UiaResult<u32> {
        // SAFETY: Valid STA `IUIAutomationElement` property read.
        Ok(unsafe { self.0.CurrentProcessId()? as u32 })
    }

    pub fn native_window_handle(&self) -> UiaResult<isize> {
        // SAFETY: Valid STA `IUIAutomationElement` property read.
        Ok(unsafe { self.0.CurrentNativeWindowHandle()?.0 as isize })
    }

    pub fn control_type_id(&self) -> UiaResult<i32> {
        // SAFETY: Valid STA `IUIAutomationElement` property read.
        Ok(unsafe { self.0.CurrentControlType()?.0 })
    }

    pub fn role(&self) -> UiaResult<&'static str> {
        Ok(control_type_role_name(self.control_type_id()?))
    }

    pub fn is_enabled(&self) -> UiaResult<bool> {
        // SAFETY: Valid STA `IUIAutomationElement` property read.
        Ok(unsafe { self.0.CurrentIsEnabled()?.as_bool() })
    }

    pub fn is_keyboard_focusable(&self) -> UiaResult<bool> {
        // SAFETY: Valid STA `IUIAutomationElement` property read.
        Ok(unsafe { self.0.CurrentIsKeyboardFocusable()?.as_bool() })
    }

    pub fn is_offscreen(&self) -> UiaResult<bool> {
        // SAFETY: Valid STA `IUIAutomationElement` property read.
        Ok(unsafe { self.0.CurrentIsOffscreen()?.as_bool() })
    }

    pub fn is_password(&self) -> UiaResult<bool> {
        // SAFETY: Valid STA `IUIAutomationElement` property read.
        Ok(unsafe { self.0.CurrentIsPassword()?.as_bool() })
    }

    pub fn bounding_rect(&self) -> UiaResult<FloatRect> {
        // SAFETY: Valid STA `IUIAutomationElement` property read.
        let r = unsafe { self.0.CurrentBoundingRectangle()? };
        Ok(FloatRect {
            x: r.left as f64,
            y: r.top as f64,
            width: (r.right - r.left).max(0) as f64,
            height: (r.bottom - r.top).max(0) as f64,
        })
    }

    pub fn set_focus(&self) -> UiaResult<()> {
        // SAFETY: Valid STA `IUIAutomationElement::SetFocus`.
        unsafe { self.0.SetFocus()? };
        Ok(())
    }

    pub fn find_first(
        &self,
        scope: TreeScope,
        cond: &IUIAutomationCondition,
    ) -> UiaResult<Option<Self>> {
        // SAFETY: Valid STA `FindFirst` call.
        match unsafe { self.0.FindFirst(scope, cond) } {
            Ok(el) => Ok(Some(Self(el))),
            Err(e) if e.code().0 == 0 => Ok(None),
            Err(e) if e.code().0 == UIA_E_ELEMENTNOTAVAILABLE_HR => {
                Err(UiaError::ElementNotAvailable)
            }
            Err(_) => Ok(None),
        }
    }

    pub fn find_all(
        &self,
        scope: TreeScope,
        cond: &IUIAutomationCondition,
    ) -> UiaResult<Vec<Self>> {
        // SAFETY: Valid STA `FindAll` call.
        match unsafe { self.0.FindAll(scope, cond) } {
            Ok(arr) => Ok(elem_array_to_vec(arr)),
            Err(e) if e.code().0 == UIA_E_ELEMENTNOTAVAILABLE_HR => {
                Err(UiaError::ElementNotAvailable)
            }
            Err(_) => Ok(Vec::new()),
        }
    }

    pub fn find_all_children(&self, ctx: &UiaContext) -> UiaResult<Vec<Self>> {
        let cond = ctx.true_condition()?;
        self.find_all(TreeScope_Children, &cond)
    }

    pub fn find_descendants_by_automation_id(
        &self,
        ctx: &UiaContext,
        auto_id: &str,
    ) -> UiaResult<Vec<Self>> {
        let cond = ctx.string_prop_condition(UIA_AutomationIdPropertyId, auto_id)?;
        self.find_all(TreeScope_Descendants, &cond)
    }

    pub fn find_descendants_by_name(&self, ctx: &UiaContext, name: &str) -> UiaResult<Vec<Self>> {
        let cond = ctx.string_prop_condition(UIA_NamePropertyId, name)?;
        self.find_all(TreeScope_Descendants, &cond)
    }

    pub fn find_descendants_by_class(
        &self,
        ctx: &UiaContext,
        class_name: &str,
    ) -> UiaResult<Vec<Self>> {
        let cond = ctx.string_prop_condition(UIA_ClassNamePropertyId, class_name)?;
        self.find_all(TreeScope_Descendants, &cond)
    }

    pub fn find_subtree_first_by_auto_id(
        &self,
        ctx: &UiaContext,
        auto_id: &str,
    ) -> UiaResult<Option<Self>> {
        let cond = ctx.string_prop_condition(UIA_AutomationIdPropertyId, auto_id)?;
        self.find_first(TreeScope_Subtree, &cond)
    }

    pub fn native_bool_prop(&self, prop_id: i32) -> Option<bool> {
        // SAFETY: `GetCurrentPropertyValueEx(..., true)` returns an owned `VARIANT` without default fallback.
        unsafe {
            let var = self
                .0
                .GetCurrentPropertyValueEx(UIA_PROPERTY_ID(prop_id), true)
                .ok()?;
            let raw = &var.as_raw().Anonymous.Anonymous;
            if raw.vt == VT_BOOL.0 {
                Some(raw.Anonymous.boolVal != 0)
            } else {
                None
            }
        }
    }

    pub fn native_string_prop(&self, prop_id: i32) -> Option<String> {
        // SAFETY: `GetCurrentPropertyValueEx(..., true)` returns an owned `VARIANT`.
        unsafe {
            let var = self
                .0
                .GetCurrentPropertyValueEx(UIA_PROPERTY_ID(prop_id), true)
                .ok()?;
            let raw = &var.as_raw().Anonymous.Anonymous;
            if raw.vt == VT_BSTR.0 {
                BSTR::try_from(&var).ok().map(|b| b.to_string())
            } else {
                None
            }
        }
    }

    pub fn native_u32_prop(&self, prop_id: i32) -> Option<u32> {
        // SAFETY: `GetCurrentPropertyValueEx(..., true)` returns an owned `VARIANT`.
        unsafe {
            let var = self
                .0
                .GetCurrentPropertyValueEx(UIA_PROPERTY_ID(prop_id), true)
                .ok()?;
            let raw = &var.as_raw().Anonymous.Anonymous;
            if raw.vt == VT_I4.0 {
                Some(raw.Anonymous.lVal as u32)
            } else if raw.vt == VT_UI4.0 {
                Some(raw.Anonymous.ulVal)
            } else {
                None
            }
        }
    }

    fn pattern_as<P: Interface>(&self, pattern_id: UIA_PATTERN_ID) -> Option<P> {
        // SAFETY: `GetCurrentPatternAs` queries for the exact COM interface `P::IID`.
        unsafe { self.0.GetCurrentPatternAs::<P>(pattern_id).ok() }
    }

    pub fn has_pattern(&self, pattern_id: i32) -> bool {
        // SAFETY: `GetCurrentPattern` returns `Ok(IUnknown)` when supported.
        unsafe { self.0.GetCurrentPattern(UIA_PATTERN_ID(pattern_id)).is_ok() }
    }

    pub fn supported_pattern_names(&self) -> Vec<&'static str> {
        const NAMES: [&str; 19] = [
            "Invoke",
            "Selection",
            "Value",
            "RangeValue",
            "Scroll",
            "ExpandCollapse",
            "Grid",
            "GridItem",
            "MultipleView",
            "Window",
            "SelectionItem",
            "Dock",
            "Table",
            "TableItem",
            "Text",
            "Toggle",
            "Transform",
            "ScrollItem",
            "LegacyIAccessible",
        ];
        let mut out = Vec::new();
        for (idx, &name) in NAMES.iter().enumerate() {
            if self.has_pattern(10000 + idx as i32) {
                out.push(name);
            }
        }
        out
    }

    pub fn invoke_pattern(&self) -> Option<IUIAutomationInvokePattern> {
        self.pattern_as(UIA_InvokePatternId)
    }

    pub fn value_pattern(&self) -> Option<IUIAutomationValuePattern> {
        self.pattern_as(UIA_ValuePatternId)
    }

    pub fn range_value_pattern(&self) -> Option<IUIAutomationRangeValuePattern> {
        self.pattern_as(UIA_RangeValuePatternId)
    }

    pub fn toggle_pattern(&self) -> Option<IUIAutomationTogglePattern> {
        self.pattern_as(UIA_TogglePatternId)
    }

    pub fn selection_item_pattern(&self) -> Option<IUIAutomationSelectionItemPattern> {
        self.pattern_as(UIA_SelectionItemPatternId)
    }

    pub fn selection_pattern(&self) -> Option<IUIAutomationSelectionPattern> {
        self.pattern_as(UIA_SelectionPatternId)
    }

    pub fn expand_collapse_pattern(&self) -> Option<IUIAutomationExpandCollapsePattern> {
        self.pattern_as(UIA_ExpandCollapsePatternId)
    }

    pub fn scroll_pattern(&self) -> Option<IUIAutomationScrollPattern> {
        self.pattern_as(UIA_ScrollPatternId)
    }

    pub fn scroll_item_pattern(&self) -> Option<IUIAutomationScrollItemPattern> {
        self.pattern_as(UIA_ScrollItemPatternId)
    }

    pub fn text_pattern(&self) -> Option<IUIAutomationTextPattern> {
        self.pattern_as(UIA_TextPatternId)
    }

    pub fn window_pattern(&self) -> Option<IUIAutomationWindowPattern> {
        self.pattern_as(UIA_WindowPatternId)
    }

    pub fn try_read_value_str(&self) -> Option<String> {
        let vp = self.value_pattern()?;
        // SAFETY: Valid `IUIAutomationValuePattern`.
        unsafe { vp.CurrentValue().ok().map(|b| b.to_string()) }
    }

    pub fn try_value_is_readonly(&self) -> Option<bool> {
        if let Some(vp) = self.value_pattern() {
            // SAFETY: Valid `IUIAutomationValuePattern`.
            return unsafe { vp.CurrentIsReadOnly().ok().map(|b| b.as_bool()) };
        }
        if let Some(rp) = self.range_value_pattern() {
            // SAFETY: Valid `IUIAutomationRangeValuePattern`.
            return unsafe { rp.CurrentIsReadOnly().ok().map(|b| b.as_bool()) };
        }
        None
    }

    pub fn try_toggle_state(&self) -> Option<ToggleState> {
        let tp = self.toggle_pattern()?;
        // SAFETY: Valid `IUIAutomationTogglePattern`.
        unsafe { tp.CurrentToggleState().ok() }
    }

    pub fn try_checked_bool(&self) -> Option<bool> {
        self.try_toggle_state().map(|s| s == ToggleState_On)
    }

    pub fn try_selected_bool(&self) -> Option<bool> {
        let sp = self.selection_item_pattern()?;
        // SAFETY: Valid `IUIAutomationSelectionItemPattern`.
        unsafe { sp.CurrentIsSelected().ok().map(|b| b.as_bool()) }
    }

    pub fn try_selection_items(&self) -> Option<Vec<UiaElem>> {
        let sp = self.selection_pattern()?;
        // SAFETY: Valid `IUIAutomationSelectionPattern`.
        unsafe { sp.GetCurrentSelection().ok().map(elem_array_to_vec) }
    }

    pub fn try_can_select_multiple(&self) -> Option<bool> {
        let sp = self.selection_pattern()?;
        // SAFETY: Valid `IUIAutomationSelectionPattern`.
        unsafe { sp.CurrentCanSelectMultiple().ok().map(|b| b.as_bool()) }
    }

    pub fn try_expand_state(&self) -> Option<ExpandCollapseState> {
        let ep = self.expand_collapse_pattern()?;
        // SAFETY: Valid `IUIAutomationExpandCollapsePattern`.
        unsafe { ep.CurrentExpandCollapseState().ok() }
    }

    pub fn try_expanded_str(&self) -> Option<&'static str> {
        self.try_expand_state().map(expand_state_name)
    }

    pub fn try_is_modal_window(&self) -> Option<bool> {
        let wp = self.window_pattern()?;
        // SAFETY: Valid `IUIAutomationWindowPattern`.
        unsafe { wp.CurrentIsModal().ok().map(|b| b.as_bool()) }
    }

    pub fn try_document_text(&self, max_chars: i32) -> Option<String> {
        let tp = self.text_pattern()?;
        // SAFETY: Valid `IUIAutomationTextPattern` + `DocumentRange`.
        unsafe {
            let doc: IUIAutomationTextRange = tp.DocumentRange().ok()?;
            doc.GetText(max_chars).ok().map(|b| b.to_string())
        }
    }

    pub fn try_selected_text(&self) -> AgyResult<String> {
        let Some(tp) = self.text_pattern() else {
            return Err(AgyError::new(
                "ACTION_UNSUPPORTED",
                "The control does not support this semantic action.",
            ));
        };
        // SAFETY: Valid `IUIAutomationTextPattern::GetSelection`.
        unsafe {
            let ranges = tp.GetSelection().map_err(|_| {
                AgyError::new(
                    "ACTION_UNSUPPORTED",
                    "Could not read text selection ranges.",
                )
            })?;
            let len = ranges.Length().unwrap_or(0);
            let mut out = String::new();
            for i in 0..len {
                if let Ok(r) = ranges.GetElement(i) {
                    if let Ok(t) = r.GetText(12000) {
                        out.push_str(&t.to_string());
                    }
                }
            }
            Ok(out)
        }
    }

    pub fn select_text_via_pattern(
        &self,
        full_query: &str,
        prefix_utf16_len: i32,
        suffix_utf16_len: i32,
    ) -> Option<AgyResult<()>> {
        let tp = self.text_pattern()?;
        // SAFETY: Valid `IUIAutomationTextPattern` search and endpoint adjustment on STA thread.
        unsafe {
            let Ok(doc) = tp.DocumentRange() else {
                return Some(Err(AgyError::with_details(
                    "ACTION_UNSUPPORTED",
                    "TextPattern DocumentRange unavailable.",
                    serde_json::json!({ "delivery": "not_sent" }),
                )));
            };
            let q_bstr = BSTR::from(full_query);
            let found = doc
                .FindText(&q_bstr, false, false)
                .ok()
                .or_else(|| doc.FindText(&q_bstr, false, true).ok());
            let Some(range) = found else {
                return Some(Err(AgyError::with_details(
                    "TARGET_NOT_FOUND",
                    "Requested text span was not found in this control.",
                    serde_json::json!({ "delivery": "not_sent" }),
                )));
            };
            if prefix_utf16_len > 0 {
                let _ = range.MoveEndpointByUnit(
                    TextPatternRangeEndpoint_Start,
                    TextUnit_Character,
                    prefix_utf16_len,
                );
            }
            if suffix_utf16_len > 0 {
                let _ = range.MoveEndpointByUnit(
                    TextPatternRangeEndpoint_End,
                    TextUnit_Character,
                    -suffix_utf16_len,
                );
            }
            let _ = self.0.SetFocus();
            if range.Select().is_err() {
                return Some(Err(AgyError::with_details(
                    "ACTION_UNSUPPORTED",
                    "TextRange Select failed on this control.",
                    serde_json::json!({ "delivery": "not_sent" }),
                )));
            }
            Some(Ok(()))
        }
    }

    pub fn invoke(&self) -> UiaResult<bool> {
        let Some(ip) = self.invoke_pattern() else {
            return Ok(false);
        };
        // SAFETY: Valid `IUIAutomationInvokePattern::Invoke`.
        unsafe { ip.Invoke()? };
        Ok(true)
    }

    pub fn select_item(&self) -> UiaResult<bool> {
        let Some(sp) = self.selection_item_pattern() else {
            return Ok(false);
        };
        // SAFETY: Valid `IUIAutomationSelectionItemPattern::Select`.
        unsafe { sp.Select()? };
        Ok(true)
    }

    pub fn toggle(&self) -> UiaResult<bool> {
        let Some(tp) = self.toggle_pattern() else {
            return Ok(false);
        };
        // SAFETY: Valid `IUIAutomationTogglePattern::Toggle`.
        unsafe { tp.Toggle()? };
        Ok(true)
    }

    pub fn expand(&self) -> UiaResult<bool> {
        let Some(ep) = self.expand_collapse_pattern() else {
            return Ok(false);
        };
        // SAFETY: Valid `IUIAutomationExpandCollapsePattern::Expand`.
        unsafe { ep.Expand()? };
        Ok(true)
    }

    pub fn collapse(&self) -> UiaResult<bool> {
        let Some(ep) = self.expand_collapse_pattern() else {
            return Ok(false);
        };
        // SAFETY: Valid `IUIAutomationExpandCollapsePattern::Collapse`.
        unsafe { ep.Collapse()? };
        Ok(true)
    }

    pub fn scroll_into_view(&self) -> UiaResult<bool> {
        let Some(sp) = self.scroll_item_pattern() else {
            return Ok(false);
        };
        // SAFETY: Valid `IUIAutomationScrollItemPattern::ScrollIntoView`.
        unsafe { sp.ScrollIntoView()? };
        Ok(true)
    }

    pub fn scroll(&self, horizontal: ScrollAmount, vertical: ScrollAmount) -> UiaResult<bool> {
        let Some(sp) = self.scroll_pattern() else {
            return Ok(false);
        };
        // SAFETY: Valid `IUIAutomationScrollPattern::Scroll`.
        unsafe { sp.Scroll(horizontal, vertical)? };
        Ok(true)
    }

    pub fn set_scroll_percent(&self, horizontal: f64, vertical: f64) -> UiaResult<bool> {
        let Some(sp) = self.scroll_pattern() else {
            return Ok(false);
        };
        // SAFETY: Valid `IUIAutomationScrollPattern::SetScrollPercent`.
        unsafe { sp.SetScrollPercent(horizontal, vertical)? };
        Ok(true)
    }

    pub fn scroll_metrics(&self) -> Option<(f64, f64, f64)> {
        let sp = self.scroll_pattern()?;
        // SAFETY: Valid `IUIAutomationScrollPattern` metric getters.
        unsafe {
            let v_pct = sp.CurrentVerticalScrollPercent().ok()?;
            let v_view = sp.CurrentVerticalViewSize().ok()?;
            let h_pct = sp.CurrentHorizontalScrollPercent().unwrap_or(-1.0);
            Some((v_pct, v_view, h_pct))
        }
    }
}

pub fn expand_state_name(state: ExpandCollapseState) -> &'static str {
    if state == ExpandCollapseState_Collapsed {
        "collapsed"
    } else if state == ExpandCollapseState_Expanded {
        "expanded"
    } else if state == ExpandCollapseState_PartiallyExpanded {
        "partiallyexpanded"
    } else if state == ExpandCollapseState_LeafNode {
        "leafnode"
    } else {
        "collapsed"
    }
}

pub fn toggle_state_is_on(state: ToggleState) -> bool {
    state == ToggleState_On
}

pub fn toggle_state_is_off(state: ToggleState) -> bool {
    state == ToggleState_Off
}

pub fn toggle_state_is_indeterminate(state: ToggleState) -> bool {
    state == ToggleState_Indeterminate
}

/// Invokes MSAA `IAccessible::accDoDefaultAction` after caller proves the UIA control at `(x, y)`,
/// matching `DesktopService.LegacyDefaultAction`.
pub fn legacy_default_action_at_point(x: i32, y: i32, expected_name: &str) -> AgyResult<()> {
    let mut accessible: Option<IAccessible> = None;
    let mut child = VARIANT::default();
    // SAFETY: `AccessibleObjectFromPoint` populates `accessible` and `child` (`VARIANT`, cleaned up on drop / `VariantClear`).
    let hr = unsafe { AccessibleObjectFromPoint(POINT { x, y }, &mut accessible, &mut child) };
    let Some(acc) = accessible.filter(|_| hr.is_ok()) else {
        return Err(AgyError::new(
            "ACTION_UNSUPPORTED",
            "No legacy accessibility primary action was available.",
        ));
    };
    // SAFETY: `acc` and `child` came from `AccessibleObjectFromPoint` on this STA thread.
    let res = unsafe {
        let acc_name = acc
            .get_accName(&child)
            .map(|b| b.to_string())
            .unwrap_or_default();
        let def_action = acc
            .get_accDefaultAction(&child)
            .map(|b| b.to_string())
            .unwrap_or_default();
        if acc_name != expected_name || def_action.trim().is_empty() {
            Err(AgyError::new(
                "ACTION_UNSUPPORTED",
                "Legacy target identity or default action could not be proven.",
            ))
        } else {
            acc.accDoDefaultAction(&child).map_err(|_| {
                AgyError::new(
                    "ACTION_UNSUPPORTED",
                    "Legacy default action failed on target.",
                )
            })
        }
    };
    // `child` is a `windows::core::VARIANT`, whose `Drop` calls `VariantClear` automatically.
    res
}
