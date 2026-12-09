#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>

#include "quickjs.h"

typedef int (*agy_qjs_interrupt_fn)(void *opaque);

typedef void (*agy_qjs_reply_writer_fn)(
    void *reply_ctx,
    const uint8_t *ptr,
    size_t len,
    int is_interrupt
);

typedef void (*agy_qjs_dispatch_fn)(
    void *opaque,
    const uint8_t *method_ptr,
    size_t method_len,
    const uint8_t *args_ptr,
    size_t args_len,
    agy_qjs_reply_writer_fn write_reply,
    void *reply_ctx
);

typedef void (*agy_qjs_output_writer_fn)(
    void *out_ctx,
    int ok,
    const uint8_t *ptr,
    size_t len
);

typedef struct AgyQjsVm {
    JSRuntime *rt;
    JSContext *ctx;
    JSValue runner;
    size_t memory_limit;
    agy_qjs_interrupt_fn interrupt_cb;
    agy_qjs_dispatch_fn dispatch_cb;
    void *opaque;
} AgyQjsVm;

typedef struct AgyReplySink {
    JSContext *ctx;
    JSValue value;
    int has_value;
} AgyReplySink;

static void agy_reply_writer(
    void *reply_ctx,
    const uint8_t *ptr,
    size_t len,
    int is_interrupt
) {
    AgyReplySink *sink = (AgyReplySink *)reply_ctx;
    if (is_interrupt != 0) {
        sink->value = JS_ThrowInternalError(sink->ctx, "%s", "Workflow was interrupted.");
        sink->has_value = 1;
        return;
    }
    const char *src = (ptr != NULL) ? (const char *)ptr : "";
    sink->value = JS_NewStringLen(sink->ctx, src, len);
    sink->has_value = 1;
}

static JSValue agy_desktop_call_closure(
    JSContext *ctx,
    JSValueConst this_val,
    int argc,
    JSValueConst *argv,
    int magic,
    void *opaque
) {
    (void)this_val;
    (void)magic;
    AgyQjsVm *vm = (AgyQjsVm *)opaque;
    if (vm == NULL || vm->dispatch_cb == NULL) {
        return JS_ThrowInternalError(ctx, "%s", "Host dispatch unavailable.");
    }

    size_t method_len = 0;
    const char *method_cstr = (argc >= 1)
        ? JS_ToCStringLen2(ctx, &method_len, argv[0], false)
        : NULL;
    if (method_cstr == NULL) {
        return JS_EXCEPTION;
    }

    size_t args_len = 0;
    const char *args_cstr = (argc >= 2)
        ? JS_ToCStringLen2(ctx, &args_len, argv[1], false)
        : NULL;
    if (args_cstr == NULL) {
        JS_FreeCString(ctx, method_cstr);
        return JS_EXCEPTION;
    }

    AgyReplySink sink;
    sink.ctx = ctx;
    sink.value = JS_UNDEFINED;
    sink.has_value = 0;

    vm->dispatch_cb(
        vm->opaque,
        (const uint8_t *)method_cstr,
        method_len,
        (const uint8_t *)args_cstr,
        args_len,
        agy_reply_writer,
        &sink
    );

    JS_FreeCString(ctx, args_cstr);
    JS_FreeCString(ctx, method_cstr);

    if (!sink.has_value) {
        return JS_ThrowInternalError(ctx, "%s", "Host dispatch produced no reply.");
    }
    return sink.value;
}

static int agy_interrupt_trampoline(JSContext *ctx, void *opaque) {
    (void)ctx;
    AgyQjsVm *vm = (AgyQjsVm *)opaque;
    if (vm != NULL && vm->interrupt_cb != NULL) {
        return vm->interrupt_cb(vm->opaque);
    }
    return 0;
}

static void agy_extract_exception(
    AgyQjsVm *vm,
    agy_qjs_output_writer_fn write_out,
    void *out_ctx
) {
    JSContext *ctx = vm->ctx;
    JSRuntime *rt = vm->rt;
    JSValue exc = JS_GetException(ctx);
    JS_RunGC(rt);

    /* Temporarily grant 1 MiB formatting headroom in case guest `state` filled the 32 MiB cap. */
    if (vm->memory_limit > 0) {
        JS_SetMemoryLimit(rt, vm->memory_limit + (1024u * 1024u));
    }

    const char *msg_cstr = NULL;
    size_t msg_len = 0;
    JSValue msg_prop = JS_UNDEFINED;
    bool have_msg_prop = false;

    if (JS_IsObject(exc)) {
        msg_prop = JS_GetPropertyStr(ctx, exc, "message");
        have_msg_prop = true;
        if (!JS_IsException(msg_prop) && !JS_IsUndefined(msg_prop) && !JS_IsNull(msg_prop)) {
            msg_cstr = JS_ToCStringLen2(ctx, &msg_len, msg_prop, false);
        } else if (JS_IsException(msg_prop)) {
            JSValue ignored = JS_GetException(ctx);
            JS_FreeValue(ctx, ignored);
        }
    }

    if (msg_cstr == NULL) {
        if (!JS_IsNull(exc) && !JS_IsUndefined(exc) && !JS_IsUninitialized(exc)) {
            msg_cstr = JS_ToCStringLen2(ctx, &msg_len, exc, false);
            if (msg_cstr == NULL && JS_HasException(ctx)) {
                JSValue ignored = JS_GetException(ctx);
                JS_FreeValue(ctx, ignored);
            }
        } else if (JS_IsNull(exc)) {
            static const char kNull[] = "null";
            write_out(out_ctx, 0, (const uint8_t *)kNull, sizeof(kNull) - 1);
            if (have_msg_prop) JS_FreeValue(ctx, msg_prop);
            JS_FreeValue(ctx, exc);
            if (vm->memory_limit > 0) JS_SetMemoryLimit(rt, vm->memory_limit);
            return;
        } else if (JS_IsUndefined(exc)) {
            static const char kUndef[] = "undefined";
            write_out(out_ctx, 0, (const uint8_t *)kUndef, sizeof(kUndef) - 1);
            if (have_msg_prop) JS_FreeValue(ctx, msg_prop);
            JS_FreeValue(ctx, exc);
            if (vm->memory_limit > 0) JS_SetMemoryLimit(rt, vm->memory_limit);
            return;
        }
    }

    if (msg_cstr != NULL) {
        write_out(out_ctx, 0, (const uint8_t *)msg_cstr, msg_len);
        JS_FreeCString(ctx, msg_cstr);
    } else {
        static const char kFallback[] = "out of memory";
        write_out(out_ctx, 0, (const uint8_t *)kFallback, sizeof(kFallback) - 1);
    }

    if (have_msg_prop) {
        JS_FreeValue(ctx, msg_prop);
    }
    JS_FreeValue(ctx, exc);
    JS_RunGC(rt);
    if (vm->memory_limit > 0) {
        JS_SetMemoryLimit(rt, vm->memory_limit);
    }
}

AgyQjsVm *agy_qjs_new(
    size_t memory_limit,
    size_t max_stack_size,
    const uint8_t *bootstrap_ptr,
    size_t bootstrap_len,
    agy_qjs_interrupt_fn interrupt_cb,
    agy_qjs_dispatch_fn dispatch_cb,
    void *opaque,
    agy_qjs_output_writer_fn write_err,
    void *err_ctx
) {
    AgyQjsVm *vm = (AgyQjsVm *)calloc(1, sizeof(AgyQjsVm));
    if (vm == NULL) {
        if (write_err != NULL) {
            static const char kAllocErr[] = "Failed to allocate AgyQjsVm.";
            write_err(err_ctx, 0, (const uint8_t *)kAllocErr, sizeof(kAllocErr) - 1);
        }
        return NULL;
    }

    JSRuntime *rt = JS_NewRuntime();
    if (rt == NULL) {
        free(vm);
        if (write_err != NULL) {
            static const char kRtErr[] = "Failed to create QuickJS runtime.";
            write_err(err_ctx, 0, (const uint8_t *)kRtErr, sizeof(kRtErr) - 1);
        }
        return NULL;
    }

    vm->rt = rt;
    vm->runner = JS_UNDEFINED;
    vm->memory_limit = memory_limit;
    vm->interrupt_cb = interrupt_cb;
    vm->dispatch_cb = dispatch_cb;
    vm->opaque = opaque;

    JS_UpdateStackTop(rt);
    if (memory_limit > 0) {
        JS_SetMemoryLimit(rt, memory_limit);
    }
    if (max_stack_size > 0) {
        JS_SetMaxStackSize(rt, max_stack_size);
    }
    JS_SetCanBlock(rt, false);
    JS_SetInterruptHandler(rt, agy_interrupt_trampoline, vm);

    JSContext *ctx = JS_NewContextRaw(rt);
    if (ctx == NULL) {
        JS_FreeRuntime(rt);
        free(vm);
        if (write_err != NULL) {
            static const char kCtxErr[] = "Failed to create QuickJS context.";
            write_err(err_ctx, 0, (const uint8_t *)kCtxErr, sizeof(kCtxErr) - 1);
        }
        return NULL;
    }
    vm->ctx = ctx;

    if (JS_AddIntrinsicBaseObjects(ctx) != 0 ||
        JS_AddIntrinsicDate(ctx) != 0 ||
        JS_AddIntrinsicEval(ctx) != 0 ||
        JS_AddIntrinsicRegExp(ctx) != 0 ||
        JS_AddIntrinsicJSON(ctx) != 0 ||
        JS_AddIntrinsicProxy(ctx) != 0 ||
        JS_AddIntrinsicMapSet(ctx) != 0 ||
        JS_AddIntrinsicTypedArrays(ctx) != 0 ||
        JS_AddIntrinsicPromise(ctx) != 0 ||
        JS_AddIntrinsicBigInt(ctx) != 0 ||
        JS_AddIntrinsicWeakRef(ctx) != 0) {
        JS_FreeContext(ctx);
        JS_FreeRuntime(rt);
        free(vm);
        if (write_err != NULL) {
            static const char kIntrErr[] = "Failed to initialize QuickJS ES2023 intrinsics.";
            write_err(err_ctx, 0, (const uint8_t *)kIntrErr, sizeof(kIntrErr) - 1);
        }
        return NULL;
    }

    JSValue global = JS_GetGlobalObject(ctx);
    JSValue call_fn = JS_NewCClosure(
        ctx,
        agy_desktop_call_closure,
        "__desktopCall",
        NULL,
        2,
        0,
        vm
    );
    if (JS_IsException(call_fn)) {
        JS_FreeValue(ctx, global);
        if (write_err != NULL) {
            agy_extract_exception(vm, write_err, err_ctx);
        }
        JS_FreeContext(ctx);
        JS_FreeRuntime(rt);
        free(vm);
        return NULL;
    }
    if (JS_SetPropertyStr(ctx, global, "__desktopCall", call_fn) < 0) {
        JS_FreeValue(ctx, global);
        if (write_err != NULL) {
            agy_extract_exception(vm, write_err, err_ctx);
        }
        JS_FreeContext(ctx);
        JS_FreeRuntime(rt);
        free(vm);
        return NULL;
    }
    JS_FreeValue(ctx, global);

    /* JS_Eval requires a NUL-terminated buffer (`input[input_len] == '\0'`). */
    char *boot_buf = (char *)malloc(bootstrap_len + 1);
    if (boot_buf == NULL) {
        JS_FreeContext(ctx);
        JS_FreeRuntime(rt);
        free(vm);
        if (write_err != NULL) {
            static const char kBootMem[] = "Failed to allocate bootstrap buffer.";
            write_err(err_ctx, 0, (const uint8_t *)kBootMem, sizeof(kBootMem) - 1);
        }
        return NULL;
    }
    if (bootstrap_len > 0 && bootstrap_ptr != NULL) {
        memcpy(boot_buf, bootstrap_ptr, bootstrap_len);
    }
    boot_buf[bootstrap_len] = '\0';

    JSValue runner = JS_Eval(ctx, boot_buf, bootstrap_len, "<agy-bootstrap>", JS_EVAL_TYPE_GLOBAL);
    free(boot_buf);

    if (JS_IsException(runner) || !JS_IsFunction(ctx, runner)) {
        if (JS_IsException(runner)) {
            if (write_err != NULL) {
                agy_extract_exception(vm, write_err, err_ctx);
            }
        } else {
            JS_FreeValue(ctx, runner);
            if (write_err != NULL) {
                static const char kNotFn[] = "Bootstrap did not return a runner function.";
                write_err(err_ctx, 0, (const uint8_t *)kNotFn, sizeof(kNotFn) - 1);
            }
        }
        JS_FreeContext(ctx);
        JS_FreeRuntime(rt);
        free(vm);
        return NULL;
    }

    vm->runner = runner;
    return vm;
}

void agy_qjs_run(
    AgyQjsVm *vm,
    const uint8_t *code_ptr,
    size_t code_len,
    agy_qjs_output_writer_fn write_out,
    void *out_ctx
) {
    if (vm == NULL || vm->ctx == NULL || vm->rt == NULL) {
        static const char kClosed[] = "Runtime is closed.";
        write_out(out_ctx, 0, (const uint8_t *)kClosed, sizeof(kClosed) - 1);
        return;
    }

    JSContext *ctx = vm->ctx;
    JSRuntime *rt = vm->rt;
    JS_UpdateStackTop(rt);

    const char *src = (code_ptr != NULL) ? (const char *)code_ptr : "";
    JSValue code_val = JS_NewStringLen(ctx, src, code_len);
    if (JS_IsException(code_val)) {
        agy_extract_exception(vm, write_out, out_ctx);
        return;
    }

    JSValue args[1] = { code_val };
    JSValue result = JS_Call(ctx, vm->runner, JS_UNDEFINED, 1, args);
    JS_FreeValue(ctx, code_val);

    if (JS_IsException(result)) {
        agy_extract_exception(vm, write_out, out_ctx);
        return;
    }

    if (JS_IsUndefined(result)) {
        JS_FreeValue(ctx, result);
        static const char kNullJson[] = "null";
        write_out(out_ctx, 1, (const uint8_t *)kNullJson, sizeof(kNullJson) - 1);
        return;
    }

    size_t out_len = 0;
    const char *out_cstr = JS_ToCStringLen2(ctx, &out_len, result, false);
    if (out_cstr == NULL) {
        JS_FreeValue(ctx, result);
        agy_extract_exception(vm, write_out, out_ctx);
        return;
    }

    write_out(out_ctx, 1, (const uint8_t *)out_cstr, out_len);
    JS_FreeCString(ctx, out_cstr);
    JS_FreeValue(ctx, result);
}

void agy_qjs_destroy(AgyQjsVm *vm) {
    if (vm == NULL) {
        return;
    }
    if (vm->ctx != NULL) {
        JS_FreeValue(vm->ctx, vm->runner);
        vm->runner = JS_UNDEFINED;
        JS_FreeContext(vm->ctx);
        vm->ctx = NULL;
    }
    if (vm->rt != NULL) {
        JS_FreeRuntime(vm->rt);
        vm->rt = NULL;
    }
    free(vm);
}
