use std::ffi::{c_int, c_void};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::slice;

#[repr(C)]
pub(crate) struct AgyQjsVm {
    _private: [u8; 0],
}

type InterruptFn = unsafe extern "C" fn(opaque: *mut c_void) -> c_int;

type ReplyWriterFn =
    unsafe extern "C" fn(reply_ctx: *mut c_void, ptr: *const u8, len: usize, is_interrupt: c_int);

type DispatchFn = unsafe extern "C" fn(
    opaque: *mut c_void,
    method_ptr: *const u8,
    method_len: usize,
    args_ptr: *const u8,
    args_len: usize,
    write_reply: ReplyWriterFn,
    reply_ctx: *mut c_void,
);

type OutputWriterFn =
    unsafe extern "C" fn(out_ctx: *mut c_void, ok: c_int, ptr: *const u8, len: usize);

extern "C" {
    fn agy_qjs_new(
        memory_limit: usize,
        max_stack_size: usize,
        bootstrap_ptr: *const u8,
        bootstrap_len: usize,
        interrupt_cb: InterruptFn,
        dispatch_cb: DispatchFn,
        opaque: *mut c_void,
        write_err: OutputWriterFn,
        err_ctx: *mut c_void,
    ) -> *mut AgyQjsVm;

    fn agy_qjs_run(
        vm: *mut AgyQjsVm,
        code_ptr: *const u8,
        code_len: usize,
        write_out: OutputWriterFn,
        out_ctx: *mut c_void,
    );

    fn agy_qjs_destroy(vm: *mut AgyQjsVm);
}

pub(crate) enum BridgeReply {
    Json(String),
    Interrupted,
}

pub(crate) type BridgeInterruptBox = Box<dyn Fn() -> bool>;
pub(crate) type BridgeDispatchBox = Box<dyn FnMut(&str, &str) -> BridgeReply>;

pub(crate) struct EngineCallbacks {
    pub should_interrupt: BridgeInterruptBox,
    pub dispatch_call: BridgeDispatchBox,
}

#[derive(Default)]
struct OutputSlot {
    ok: bool,
    text: String,
}

unsafe extern "C" fn interrupt_trampoline(opaque: *mut c_void) -> c_int {
    if opaque.is_null() {
        return 1;
    }
    let res = catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: `opaque` points to a heap-pinned `EngineCallbacks` owned by `QjsEngine`
        // on the same thread for the entire lifetime of `AgyQjsVm`.
        let callbacks = unsafe { &*(opaque as *const EngineCallbacks) };
        c_int::from((callbacks.should_interrupt)())
    }));
    res.unwrap_or(1)
}

unsafe extern "C" fn dispatch_trampoline(
    opaque: *mut c_void,
    method_ptr: *const u8,
    method_len: usize,
    args_ptr: *const u8,
    args_len: usize,
    write_reply: ReplyWriterFn,
    reply_ctx: *mut c_void,
) {
    if opaque.is_null() {
        // SAFETY: `write_reply` and `reply_ctx` are valid for the duration of this C callback.
        unsafe { write_reply(reply_ctx, std::ptr::null(), 0, 1) };
        return;
    }

    let outcome = catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: QuickJS supplies valid UTF-8/CESU-8 buffers for `(method_ptr, method_len)`
        // and `(args_ptr, args_len)` during the synchronous callback invocation.
        let method_bytes = if method_ptr.is_null() || method_len == 0 {
            &[][..]
        } else {
            unsafe { slice::from_raw_parts(method_ptr, method_len) }
        };
        let args_bytes = if args_ptr.is_null() || args_len == 0 {
            &[][..]
        } else {
            unsafe { slice::from_raw_parts(args_ptr, args_len) }
        };

        let method_cow = String::from_utf8_lossy(method_bytes);
        let args_cow = String::from_utf8_lossy(args_bytes);

        // SAFETY: `opaque` points to `EngineCallbacks` on this single-threaded QuickJS VM,
        // and QuickJS never invokes `__desktopCall` re-entrantly while blocked here.
        let callbacks = unsafe { &mut *(opaque as *mut EngineCallbacks) };
        (callbacks.dispatch_call)(&method_cow, &args_cow)
    }));

    match outcome {
        Ok(BridgeReply::Json(json)) => {
            let bytes = json.as_bytes();
            // SAFETY: `bytes` remains alive until `write_reply` copies it into a QuickJS string.
            unsafe { write_reply(reply_ctx, bytes.as_ptr(), bytes.len(), 0) };
        }
        Ok(BridgeReply::Interrupted) | Err(_) => {
            // SAFETY: Signals an uncatchable `InternalError` inside QuickJS.
            unsafe { write_reply(reply_ctx, std::ptr::null(), 0, 1) };
        }
    }
}

unsafe extern "C" fn output_writer_trampoline(
    out_ctx: *mut c_void,
    ok: c_int,
    ptr: *const u8,
    len: usize,
) {
    if out_ctx.is_null() {
        return;
    }
    let _ = catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: `out_ctx` points to a stack `OutputSlot` valid for the synchronous C call,
        // and `(ptr, len)` is valid for `len` bytes when `len > 0 && !ptr.is_null()`.
        let slot = unsafe { &mut *(out_ctx as *mut OutputSlot) };
        slot.ok = ok != 0;
        if ptr.is_null() || len == 0 {
            slot.text.clear();
        } else {
            let bytes = unsafe { slice::from_raw_parts(ptr, len) };
            slot.text = String::from_utf8_lossy(bytes).into_owned();
        }
    }));
}

/// Thread-confined safe wrapper around QuickJS-NG `AgyQjsVm`.
///
/// Intentionally `!Send` and `!Sync` via raw pointer `*mut AgyQjsVm`: created, executed,
/// and dropped exclusively on the dedicated QuickJS worker thread.
pub(crate) struct QjsEngine {
    vm: *mut AgyQjsVm,
    _callbacks: Box<EngineCallbacks>,
}

impl QjsEngine {
    pub(crate) fn new(
        memory_limit: usize,
        max_stack_size: usize,
        bootstrap_js: &str,
        callbacks: EngineCallbacks,
    ) -> Result<Self, String> {
        let mut boxed_cb = Box::new(callbacks);
        let opaque = (&mut *boxed_cb as *mut EngineCallbacks).cast::<c_void>();
        let mut err_slot = OutputSlot::default();
        let err_ctx = (&mut err_slot as *mut OutputSlot).cast::<c_void>();

        // SAFETY: `bootstrap_js` slice and `err_slot` live across `agy_qjs_new`, and `opaque`
        // points to `boxed_cb` whose heap address remains stable until `Drop` destroys `vm` first.
        let vm = unsafe {
            agy_qjs_new(
                memory_limit,
                max_stack_size,
                bootstrap_js.as_ptr(),
                bootstrap_js.len(),
                interrupt_trampoline,
                dispatch_trampoline,
                opaque,
                output_writer_trampoline,
                err_ctx,
            )
        };

        if vm.is_null() {
            let msg = if err_slot.text.is_empty() {
                "Failed to initialize QuickJS runtime.".to_string()
            } else {
                err_slot.text
            };
            return Err(msg);
        }

        Ok(Self {
            vm,
            _callbacks: boxed_cb,
        })
    }

    pub(crate) fn eval_workflow(&mut self, code: &str) -> Result<String, String> {
        let mut slot = OutputSlot::default();
        let out_ctx = (&mut slot as *mut OutputSlot).cast::<c_void>();

        // SAFETY: `self.vm` is a valid non-null VM handle owned exclusively by this thread,
        // and `code` + `slot` remain valid for the entire synchronous call.
        unsafe {
            agy_qjs_run(
                self.vm,
                code.as_ptr(),
                code.len(),
                output_writer_trampoline,
                out_ctx,
            );
        }

        if slot.ok {
            Ok(slot.text)
        } else {
            Err(slot.text)
        }
    }
}

impl Drop for QjsEngine {
    fn drop(&mut self) {
        if !self.vm.is_null() {
            // SAFETY: `self.vm` was created by `agy_qjs_new` on this thread and has not been freed.
            // Destroying `self.vm` inside `Drop::drop` runs strictly before `self._callbacks` drops.
            unsafe { agy_qjs_destroy(self.vm) };
            self.vm = std::ptr::null_mut();
        }
    }
}
