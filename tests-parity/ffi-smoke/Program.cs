// Differential port of legacy tests/ffi/Program.cs (14 checks).
// Usage: FfiDifferential <dllPath> <helperExe> <fixtureExe>
// Records every check outcome (instead of aborting on first failure) and prints one JSON summary line.
using System.Diagnostics;
using System.Runtime.InteropServices;
using System.Text.Json;

internal static class Program
{
    [UnmanagedFunctionPointer(CallingConvention.Cdecl)] private delegate int Init(uint version);
    [UnmanagedFunctionPointer(CallingConvention.Cdecl)] private delegate int Create([MarshalAs(UnmanagedType.LPWStr)] string helper, [MarshalAs(UnmanagedType.LPWStr)] string pipe, out IntPtr client);
    [UnmanagedFunctionPointer(CallingConvention.Cdecl)] private delegate int Call(IntPtr client, [MarshalAs(UnmanagedType.LPUTF8Str)] string method, [MarshalAs(UnmanagedType.LPUTF8Str)] string parameters, out IntPtr response);
    [UnmanagedFunctionPointer(CallingConvention.Cdecl)] private delegate void Free(IntPtr response);
    [UnmanagedFunctionPointer(CallingConvention.Cdecl)] private delegate void Destroy(IntPtr client);

    private static readonly List<object> Results = new();
    private static void Record(string name, bool pass, string? detail = null) { Results.Add(new { name, pass, detail }); Console.Error.WriteLine((pass ? "PASS " : "FAIL ") + name + (detail == null ? "" : " :: " + detail)); }

    private static void Main(string[] args)
    {
        var dll = args[0]; var helper = args[1]; var fixturePath = args[2];
        var library = NativeLibrary.Load(dll);
        var exports = new[] { "agy_init", "agy_client_create", "agy_call", "agy_free", "agy_client_destroy" };
        Record("exports present", exports.All(e => NativeLibrary.TryGetExport(library, e, out _)));
        var init = Marshal.GetDelegateForFunctionPointer<Init>(NativeLibrary.GetExport(library, "agy_init"));
        var create = Marshal.GetDelegateForFunctionPointer<Create>(NativeLibrary.GetExport(library, "agy_client_create"));
        var call = Marshal.GetDelegateForFunctionPointer<Call>(NativeLibrary.GetExport(library, "agy_call"));
        var free = Marshal.GetDelegateForFunctionPointer<Free>(NativeLibrary.GetExport(library, "agy_free"));
        var destroy = Marshal.GetDelegateForFunctionPointer<Destroy>(NativeLibrary.GetExport(library, "agy_client_destroy"));
        var pipe = "agy-ffi-diff-" + Guid.NewGuid().ToString("N");
        IntPtr client = IntPtr.Zero;
        Process? fixture = null;
        string Raw(string method, string json)
        {
            var status = call(client, method, json, out var response);
            if (status != 0) return "STATUS:" + status;
            try { return Marshal.PtrToStringUTF8(response)!; } finally { free(response); }
        }
        (bool ok, JsonElement data, string raw) Request(string method, object parameters)
        {
            var raw = Raw(method, JsonSerializer.Serialize(parameters, new JsonSerializerOptions { WriteIndented = true }));
            if (raw.StartsWith("STATUS:")) return (false, default, raw);
            using var doc = JsonDocument.Parse(raw);
            var root = doc.RootElement;
            var ok = root.GetProperty("ok").GetBoolean();
            return (ok, ok ? root.GetProperty("data").Clone() : root.GetProperty("error").Clone(), raw.Length > 400 ? raw[..400] : raw);
        }
        string ErrCode((bool ok, JsonElement data, string raw) r) => r.ok ? "ok" : (r.raw.StartsWith("STATUS:") ? r.raw : (r.data.TryGetProperty("code", out var c) ? c.GetString()! : "?"));
        try
        {
            Record("1 rejects incompatible ABI version", init(999) == 1);
            Record("2 create requires init", create(helper, pipe, out client) == 1 && client == IntPtr.Zero);
            Record("3 creates client", init(1) == 0 && create(helper, pipe, out client) == 0 && client != IntPtr.Zero);
            Record("4 rejects invalid method syntax", call(client, "bad\"method", "{}", out var invalid) == 1 && invalid == IntPtr.Zero);
            Record("5 rejects malformed JSON before connecting", call(client, "system", "{invalid-json}", out invalid) == 1 && invalid == IntPtr.Zero);
            // Extra contract probes
            Record("5b rejects non-object root", call(client, "system", "[1]", out invalid) == 1);
            Record("5c rejects depth > 40", call(client, "system", "{\"a\":" + string.Concat(Enumerable.Repeat("[", 41)) + string.Concat(Enumerable.Repeat("]", 41)) + "}", out invalid) == 1);
            Record("5d accepts depth == 40", Raw("system", "{\"a\":" + string.Concat(Enumerable.Repeat("[", 39)) + string.Concat(Enumerable.Repeat("]", 39)) + "}") is var d40 && !d40.StartsWith("STATUS:1"), null);
            Record("5e rejects method > 32 chars", call(client, new string('a', 33), "{}", out invalid) == 1);
            Record("5f rejects uppercase method", call(client, "System", "{}", out invalid) == 1);
            Record("5g rejects relative helper", create("agy.exe", pipe, out var c2) == 1 && c2 == IntPtr.Zero);
            Record("5h rejects bad pipe chars", create(helper, "bad_pipe", out c2) == 1);
            Record("5i rejects quoted helper", create("C:\\a\"b.exe", pipe, out c2) == 1);
            var statusR = Request("system", new { operation = "status" });
            int enginePid = statusR.ok ? statusR.data.GetProperty("process_id").GetInt32() : -1;
            Record("6 launches and calls the same Windows engine", statusR.ok && statusR.data.GetProperty("platform").GetString() == "windows", statusR.ok ? null : statusR.raw);
            var title = "AGY FFI " + Guid.NewGuid().ToString("N")[..10];
            var start = new ProcessStartInfo(fixturePath) { UseShellExecute = false };
            start.ArgumentList.Add(title);
            fixture = Process.Start(start)!;
            var opened = Request("query", new { operation = "window_wait", query = title, timeout_ms = 5000 });
            Record("7a window_wait outcome", opened.ok, ErrCode(opened));
            string? reference = null;
            if (opened.ok)
            {
                var windowId = opened.data.GetProperty("windows").EnumerateArray().Single(w => w.GetProperty("pid").GetInt32() == fixture.Id).GetProperty("id").GetString()!;
                var found = Request("find", new { window_id = windowId, name = "Message", role = "edit" });
                reference = found.ok ? found.data.GetProperty("items")[0].GetProperty("ref").GetString() : null;
                var changed = Request("act", new { action = "set_value", @ref = reference, text = "C ABI tiếng Việt", expect = new { property = "value", equals = "C ABI tiếng Việt" } });
                Record("7 drives and verifies a real Unicode UI edit", changed.ok && changed.data.GetProperty("verification").GetString() == "passed", ErrCode(changed));
                var cap = Request("capture", new { window_id = windowId, max_dimension = 300 });
                if (cap.ok) { var png = Convert.FromBase64String(cap.data.GetProperty("image").GetString()!); Record("11 real in-memory window capture", png.Length > 8 && png[1] == 'P' && png[2] == 'N' && png[3] == 'G'); }
                else Record("11 real in-memory window capture", false, ErrCode(cap));
            }
            var badBatch = JsonSerializer.Serialize(new { commands = new object[] {
                new { method = "act", @params = new { action = "set_value", @ref = reference ?? "r-x", text = "must-not-write" } },
                new { method = "act", @params = new { action = "press_key", @ref = reference ?? "r-x", key = "NotAKey" } } } });
            var bbStatus = call(client, "batch", badBatch, out var failedBatch);
            Record("8 receives native batch validation result", bbStatus == 0, "status " + bbStatus);
            if (bbStatus == 0) { try { using var e = JsonDocument.Parse(Marshal.PtrToStringUTF8(failedBatch)!); Record("9 batch preflight rejects invalid later key", !e.RootElement.GetProperty("ok").GetBoolean(), e.RootElement.GetProperty("error").GetProperty("code").GetString() + ": " + e.RootElement.GetProperty("error").GetProperty("message").GetString()); } finally { free(failedBatch); } }
            if (reference != null)
            {
                var read = Request("query", new { operation = "get", @ref = reference, property = "value" });
                Record("10 preserves refs across calls + pretty JSON", read.ok && read.data.GetProperty("value").GetString() == "C ABI tiếng Việt", ErrCode(read));
            }
            var reads = Enumerable.Range(0, 4).Select(_ => Task.Run(() => Request("system", new { operation = "control_status" }))).ToArray();
            Task.WaitAll(reads);
            Record("12 concurrent calls on one client serialize without mixing", reads.All(t => t.Result.ok && t.Result.data.TryGetProperty("paused", out _)));
            Record("12b pretty multi-line JSON compaction accepted", Request("system", new { operation = "status", diagnostic = false }).ok);
            var shut = Request("shutdown", new { });
            Record("13 acknowledges daemon shutdown", shut.ok && shut.data.GetProperty("stopped").GetBoolean(), shut.raw);
            bool exited = false;
            try { using var engine = Process.GetProcessById(enginePid); exited = engine.WaitForExit(3000); } catch (ArgumentException) { exited = true; }
            Record("14 daemon process exits after shutdown", exited);
        }
        catch (Exception ex) { Record("unexpected exception", false, ex.ToString()); }
        finally
        {
            if (client != IntPtr.Zero) { try { _ = Raw("shutdown", "{}"); } catch { } destroy(client); }
            if (fixture != null && !fixture.HasExited) fixture.Kill();
            fixture?.Dispose(); NativeLibrary.Free(library);
        }
        Console.WriteLine(JsonSerializer.Serialize(Results));
    }
}
