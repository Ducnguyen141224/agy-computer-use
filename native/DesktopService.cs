using System.Diagnostics;
using System.Drawing;
using System.Drawing.Imaging;
using System.IO;
using System.Text;
using System.Text.Json;
using System.Windows.Automation;
using System.Windows.Automation.Text;

namespace AgyComputerUse;

internal sealed partial class DesktopService : IDisposable
{
    private readonly string epoch = Guid.NewGuid().ToString("N")[..8];
    private readonly Dictionary<string, WindowEntry> windows = new();
    private readonly Dictionary<string, ElementEntry> references = new();
    private readonly Dictionary<string, Observation> observations = new();
    private readonly Dictionary<string, CaptureEntry> captures = new();
    private readonly Dictionary<int, (long Started, long CheckedAt)> processStartCache = new();
    private long sequence;
    private static readonly TimeSpan RefLifetime = TimeSpan.FromMinutes(2);
    private sealed record WindowEntry(string Id, IntPtr Handle, int Pid, long Started);
    private sealed record ElementEntry(string Ref, WindowEntry Window, AutomationElement Element, string RuntimeId, int ElementPid, long ElementStarted, int Type, string Name, string AutomationId, string Ancestry, DateTime Expires);
    private sealed record Observation(string WindowId, string Scope, bool Complete, List<UiItem> Items, DateTime Created);
    private sealed record CaptureEntry(WindowEntry? Window, Native.Rect Rect, int ImageWidth, int ImageHeight, DateTime Created, string? DisplayId = null, Dictionary<string, Native.Rect>? WindowBounds = null, List<MarkEntry>? Marks = null, LocalOcr.OcrScanResult? OcrScan = null);
    private sealed record ItemBounds(int X, int Y, int Width, int Height);
    private sealed record UiItem(string Ref, string Role, string Name, string? Context, string? Value, bool? Enabled, bool? Offscreen, bool? Password, bool? Checked, bool? Selected, string? Expanded, bool? More, ItemBounds? Bounds);

    public object Dispatch(string method, JsonElement args)
    {
        if (workflowLease != null && DateTime.UtcNow >= workflowLeaseDeadline) { ReleaseWorkflowLease(); throw new DesktopError("WORKFLOW_EXPIRED", "Workflow lease expired. Inspect UI; no action was retried."); }
        if (method == "lease") return WorkflowLease(args);
        if (method == "presentation") return PresentationLease(args);
        if (method == "ocr") return InternalBrowserOcr(args);
        Prune();
        ValidateCommand(method, args);
        using var input = IsControlMutation(method, args) || method == "read" && args.Text("operation") == "collect" ? new InputLease() : null;
        var metadata = method == "system" && args.Text("operation") is "status" or "permissions" or "version" or "control_status" or "control_stop" or "control_resume" or "control_end";
        if (!metadata) { EnsureDesktop(); ControlPresentation.TouchArmed(); }
        var wantsOverlay = method != "batch" && !(method == "act" && args.Flag("background")) && (IsControlMutation(method, args) || method == "read" && args.Text("operation") == "collect");
        if (wantsOverlay) EnsureWorkflowPresentation();
        using var activity = wantsOverlay ? ControlPresentation.Begin() : null;
        return method switch
        {
            "windows" => ListWindows(args),
            "observe" => Observe(args, false),
            "find" => Observe(args, true),
            "act" => Act(args),
            "capture" => Capture(args),
            "system" => SystemOperation(args),
            "query" => Query(args),
            "read" => ReadText(args),
            "batch" => Batch(args),
            "session" => Session(args),
            _ => throw new DesktopError("INVALID_ARGUMENT", "Unknown desktop operation.")
        };
    }
    private static bool IsControlMutation(string method, JsonElement args) => args.Flag("open") || method is "act" or "batch" || method == "system" && args.Text("operation") is not ("status" or "permissions" or "version" or "list_apps" or "list_displays" or "window_info" or "clipboard_get" or "list_surfaces" or "list_notifications" or "cursor_status" or "cursor_config" or "cursor_remove" or "control_status" or "control_resume" or "control_stop" or "control_start" or "control_end");
    public void Dispose() { ReleaseWorkflowLease(); foreach(var activity in presentationLeases.Values) activity.Dispose(); presentationLeases.Clear(); ControlPresentation.Close(); CursorOverlay.Close(); WindowCapture.DisposeShared(); Native.ReleaseOwnedInput(); ClearWatches(); Native.CloseShellCommandWindow(); StaDispatcher.Shutdown(); }

    private static void EnsureDesktop()
    {
        if (!Native.InteractiveDesktop()) throw new DesktopError("DESKTOP_UNAVAILABLE", "The default interactive desktop is unavailable, locked, or differs from the helper desktop.");
    }

    internal object ListWindows(JsonElement args)
    {
        var query = args.Text("query") ?? "";
        var limit = args.Number("limit", 30, 1, 60);
        var items = new List<object>();
        var found = new Dictionary<string, WindowEntry>();
        Native.EnumerateAllWindows((handle, _) =>
        {
            try
            {
                if (handle == CursorOverlay.WindowHandle || ControlPresentation.OwnsWindow(handle) || !Native.IsWindowVisible(handle) || Native.IsCloaked(handle)) return true;
                var titleBuffer = new StringBuilder(1024);
                Native.GetWindowText(handle, titleBuffer, titleBuffer.Capacity);
                var title = titleBuffer.ToString();
                if (string.IsNullOrWhiteSpace(title)) return true;
                Native.GetWindowThreadProcessId(handle, out var pid);
                using var process = Process.GetProcessById((int)pid);
                var app = process.ProcessName;
                if (query.Length > 0 && !MatchesLoose(title, query) && !MatchesLoose(app, query)) return true;
                var start = process.StartTime.ToUniversalTime().Ticks;
                var id = $"w-{pid}-{start:x}-{handle.ToInt64():x}";
                var entry = new WindowEntry(id, handle, (int)pid, start);
                found[id] = entry;
                if (items.Count < limit) items.Add(new { id, app, title = Trim(title, 200), pid, minimized = Native.IsIconic(handle), foreground = Native.GetForegroundWindow() == handle });
            }
            catch { /* An application can exit while the window list is being read. */ }
            return true;
        }, IntPtr.Zero);
        foreach (var entry in found) windows[entry.Key] = entry.Value;
        foreach (var key in windows.Keys.ToArray()) if (!Native.IsWindow(windows[key].Handle)) windows.Remove(key);
        return new { windows = items, total = found.Count, complete = found.Count <= limit };
    }

    private WindowEntry GetWindow(string? id)
    {
        if (id == null || !windows.TryGetValue(id, out var entry)) throw new DesktopError("WINDOW_NOT_FOUND", "Choose a window_id returned by desktop_windows in this server session.");
        if (!Native.IsWindow(entry.Handle)) throw new DesktopError("WINDOW_NOT_FOUND", "The window has closed. List windows again.");
        Native.GetWindowThreadProcessId(entry.Handle, out var pid);
        if (pid != entry.Pid) throw new DesktopError("WINDOW_CHANGED", "The window owner changed. List windows again.");
        if (ProcessStarted(entry.Pid) != entry.Started)
            throw new DesktopError("WINDOW_CHANGED", "The window owner changed. List windows again.");
        return entry;
    }

    private ElementEntry Resolve(string? reference, bool checkName = true, string deliveryOnStale = "not_sent")
    {
        if (reference == null || !references.TryGetValue(reference, out var entry))
            throw new DesktopError("STALE_REF", "Ref is missing or expired. Observe again.", new { delivery = deliveryOnStale });
        if (entry.Expires < DateTime.UtcNow)
            throw new DesktopError("STALE_REF", "Ref is missing or expired. Observe again.", BuildStaleRefDetails(entry, "expired", deliveryOnStale));
        GetWindow(entry.Window.Id);
        int currentPid, currentType;
        string currentAutoId, currentName, currentRuntime, currentAncestry;
        try
        {
            var current = entry.Element.Current;
            currentPid = current.ProcessId;
            currentType = current.ControlType.Id;
            currentAutoId = current.AutomationId;
            currentName = current.Name;
            currentRuntime = RuntimeId(entry.Element);
            currentAncestry = Ancestry(entry.Element, entry.Window);
        }
        catch (ElementNotAvailableException)
        {
            throw new DesktopError("STALE_REF", "Element is no longer available. Observe again or use rebind_candidates.", BuildStaleRefDetails(entry, "element_unavailable", deliveryOnStale));
        }
        catch (System.Runtime.InteropServices.COMException)
        {
            throw new DesktopError("STALE_REF", "Element is no longer available. Observe again or use rebind_candidates.", BuildStaleRefDetails(entry, "element_unavailable", deliveryOnStale));
        }

        string? reason = null;
        if (currentPid != entry.ElementPid || ProcessStarted(entry.ElementPid) != entry.ElementStarted) reason = "process_changed";
        else if (currentRuntime != entry.RuntimeId) reason = "runtime_id_changed";
        else if (currentType != entry.Type) reason = "control_type_changed";
        else if (currentAutoId != entry.AutomationId) reason = "automation_id_changed";
        else if (currentAncestry != entry.Ancestry) reason = "ancestry_changed";
        else if (checkName && currentName != entry.Name) reason = "name_changed";

        if (reason != null)
            throw new DesktopError("STALE_REF", "Element identity changed. Observe again or use rebind_candidates.", BuildStaleRefDetails(entry, reason, deliveryOnStale));
        return entry;
    }

    private static string ControlTypeRoleName(int controlTypeId) => controlTypeId switch
    {
        50000 => "button", 50001 => "calendar", 50002 => "checkbox", 50003 => "combobox",
        50004 => "edit", 50005 => "hyperlink", 50006 => "image", 50007 => "listitem",
        50008 => "list", 50009 => "menu", 50010 => "menubar", 50011 => "menuitem",
        50012 => "progressbar", 50013 => "radiobutton", 50014 => "scrollbar", 50015 => "slider",
        50016 => "spinner", 50017 => "statusbar", 50018 => "tab", 50019 => "tabitem",
        50020 => "text", 50021 => "toolbar", 50022 => "tooltip", 50023 => "tree",
        50024 => "treeitem", 50025 => "custom", 50026 => "group", 50028 => "datagrid",
        50029 => "dataitem", 50030 => "document", 50032 => "window", 50033 => "pane",
        _ => "control"
    };

    private object BuildStaleRefDetails(ElementEntry stale, string reason, string delivery)
    {
        UiItem[]? candidates = null;
        try
        {
            if (ValidWindow(stale.Window) && !Native.IsIconic(stale.Window.Handle))
                candidates = FindRebindCandidates(stale, reason);
        }
        catch { }

        return new
        {
            delivery,
            stale_reason = reason,
            window_id = stale.Window.Id,
            previous = new
            {
                role = ControlTypeRoleName(stale.Type),
                name = Trim(stale.Name, 120),
                automation_id = string.IsNullOrEmpty(stale.AutomationId) ? null : stale.AutomationId
            },
            rebind_candidates = candidates is { Length: > 0 } ? candidates : null
        };
    }

    private UiItem[] FindRebindCandidates(ElementEntry stale, string reason)
    {
        var results = new List<(UiItem Item, int Score)>();
        if (reason is "name_changed" or "ancestry_changed")
        {
            try
            {
                var cur = stale.Element.Current;
                if (!cur.IsPassword && cur.ControlType.Id == stale.Type && RuntimeId(stale.Element) == stale.RuntimeId)
                {
                    var freshRef = AddRef(stale.Window, stale.Element);
                    results.Add((ReadItem(freshRef, stale.Element, "", false, stale.Window, false), 1000));
                    return results.Select(r => r.Item).ToArray();
                }
            }
            catch { }
        }

        if (string.IsNullOrEmpty(stale.AutomationId) && string.IsNullOrEmpty(stale.Name)) return [];
        var sw = Stopwatch.StartNew();
        var visited = 0;
        var rawMatches = new List<(AutomationElement El, AutomationElement.CachedSnapshot Snap, string Context, AncestryChain? Chain, int Score)>();
        var root = AutomationElement.FromHandleBuildCache(stale.Window.Handle);
        var queue = new Queue<(AutomationElement El, int Depth, string Context, AncestryChain? Chain)>();
        queue.Enqueue((root, 0, "", null));
        var walker = TreeWalker.ControlViewWalker;

        while (queue.Count > 0 && visited < 250 && sw.ElapsedMilliseconds < 120)
        {
            var (el, level, ctx, chain) = queue.Dequeue();
            try
            {
                visited++;
                var snap = el.ReadCached();
                if (level > 0 && !snap.IsPassword && snap.ControlTypeId == stale.Type)
                {
                    var sameAuto = !string.IsNullOrEmpty(stale.AutomationId) && snap.AutomationId == stale.AutomationId;
                    var exactName = !string.IsNullOrEmpty(stale.Name) && string.Equals(snap.Name, stale.Name, StringComparison.OrdinalIgnoreCase);
                    var looseName = !exactName && !string.IsNullOrEmpty(stale.Name) && MatchesLoose(snap.Name, stale.Name);
                    if (sameAuto || exactName || looseName)
                    {
                        var score = (sameAuto ? 400 : 0) + (exactName ? 200 : looseName ? 80 : 0) + (!snap.IsOffscreen ? 100 : 0) + (snap.IsEnabled ? 50 : 0);
                        rawMatches.Add((el, snap, ctx, chain, score));
                    }
                }
                if (level >= 10) continue;
                var nextCtx = string.IsNullOrWhiteSpace(snap.Name) || level == 0 ? ctx : Trim(string.IsNullOrEmpty(ctx) ? snap.Name : $"{ctx} / {snap.Name}", 160);
                var selfPart = $"{snap.RuntimeId}:{snap.ControlTypeId}:{snap.AutomationId}:{snap.Name}";
                var childChain = snap.NativeWindowHandle == stale.Window.Handle.ToInt64()
                    ? new AncestryChain(selfPart, null)
                    : new AncestryChain(selfPart, level == 0 && chain == null ? AncestryChainFrom(el, stale.Window) : chain);
                var child = walker.GetFirstChildCached(el);
                while (child != null && queue.Count + visited < 250 && sw.ElapsedMilliseconds < 120)
                {
                    queue.Enqueue((child, level + 1, nextCtx, childChain));
                    child = walker.GetNextSiblingCached(child);
                }
            }
            catch { }
        }

        foreach (var m in rawMatches.OrderByDescending(x => x.Score).Take(3))
        {
            var r = AddRef(stale.Window, m.El, m.Snap, FormatChain(m.Chain));
            results.Add((ReadItem(r, m.El, m.Snap, m.Context, false, stale.Window, false), m.Score));
        }
        return results.Select(r => r.Item).ToArray();
    }

    private string AddRef(WindowEntry window, AutomationElement element)
    {
        var current = element.Current;
        var runtime = RuntimeId(element);
        // Refs remain snapshot-scoped. A diff includes replacement refs for every changed item.
        var reference = $"@{epoch}:{++sequence}";
        references[reference] = new(reference, window, element, runtime, current.ProcessId, ProcessStarted(current.ProcessId), current.ControlType.Id, current.Name, current.AutomationId, Ancestry(element, window), DateTime.UtcNow + RefLifetime);
        return reference;
    }

    private string AddRef(WindowEntry window, AutomationElement element, AutomationElement.CachedSnapshot snap, string ancestry)
    {
        var reference = $"@{epoch}:{++sequence}";
        references[reference] = new(reference, window, element, snap.RuntimeId, snap.ProcessId, ProcessStartedCached(snap.ProcessId), snap.ControlTypeId, snap.Name, snap.AutomationId, ancestry, DateTime.UtcNow + RefLifetime);
        return reference;
    }

    private long ProcessStartedCached(int pid)
    {
        var now = Environment.TickCount64;
        if (processStartCache.TryGetValue(pid, out var cached) && now - cached.CheckedAt < 5000) return cached.Started;
        var started = ProcessStarted(pid);
        if (processStartCache.Count >= 256) processStartCache.Clear();
        processStartCache[pid] = (started, now);
        return started;
    }

    private sealed record AncestryChain(string Part, AncestryChain? Next);
    private static AncestryChain? AncestryChainFrom(AutomationElement element, WindowEntry window)
    {
        var parts = new List<string>();
        var parent = TreeWalker.ControlViewWalker.GetParent(element);
        for (var depth = 0; parent != null && depth < 64; depth++)
        {
            var current = parent.Current;
            parts.Add($"{RuntimeId(parent)}:{current.ControlType.Id}:{current.AutomationId}:{current.Name}");
            if (current.NativeWindowHandle == window.Handle.ToInt64()) break;
            parent = TreeWalker.ControlViewWalker.GetParent(parent);
        }
        AncestryChain? chain = null;
        for (var i = parts.Count - 1; i >= 0; i--) chain = new(parts[i], chain);
        return chain;
    }
    private static string FormatChain(AncestryChain? chain)
    {
        if (chain == null) return "";
        var parts = new List<string>();
        for (var cur = chain; cur != null && parts.Count < 64; cur = cur.Next) parts.Add(cur.Part);
        return string.Join("|", parts);
    }

    private static string RuntimeId(AutomationElement element) => string.Join(".", element.GetRuntimeId());
    private static long ProcessStarted(int pid)
    {
        if (pid == 0) return 0;
        try { using var process = Process.GetProcessById(pid); return process.StartTime.ToUniversalTime().Ticks; }
        catch (ArgumentException) { throw new DesktopError("STALE_REF", "The owning process exited. Observe again."); }
        catch (System.ComponentModel.Win32Exception) { throw new DesktopError("PERMISSION_DENIED", "The process generation could not be read, so its control identity cannot be proven."); }
    }
    private static string Ancestry(AutomationElement element, WindowEntry window)
    {
        var parts = new List<string>();
        var parent = TreeWalker.ControlViewWalker.GetParent(element);
        for (var depth = 0; parent != null && depth < 64; depth++)
        {
            var current = parent.Current;
            parts.Add($"{RuntimeId(parent)}:{current.ControlType.Id}:{current.AutomationId}:{current.Name}");
            if (current.NativeWindowHandle == window.Handle.ToInt64()) break;
            parent = TreeWalker.ControlViewWalker.GetParent(parent);
        }
        return string.Join("|", parts);
    }
    private static string Role(AutomationElement element) => element.Current.ControlType.ProgrammaticName.Replace("ControlType.", "").ToLowerInvariant();
    private static string Trim(string? value, int max) => value == null ? "" : value.Length <= max ? value : value[..max] + "…";

    internal object Observe(JsonElement args, bool find)
    {
        var rootRef = args.Text("root_ref");
        ElementEntry? rootEntry = rootRef == null ? null : Resolve(rootRef);
        var window = GetWindow(args.Text("window_id") ?? rootEntry?.Window.Id);
        if (rootEntry != null && rootEntry.Window.Id != window.Id) throw new DesktopError("INVALID_ARGUMENT", "root_ref belongs to another window.");
        if (Native.IsIconic(window.Handle)) throw new DesktopError("WINDOW_MINIMIZED", "Restore the window with desktop_act focus_window before observing.");
        var root = rootEntry != null ? rootEntry.Element.BuildUpdatedCache() : AutomationElement.FromHandleBuildCache(window.Handle);
        var rootChain = rootEntry != null ? AncestryChainFrom(rootEntry.Element, window) : null;
        var depth = args.Number("depth", find ? 12 : 3, 1, 50);
        var limit = args.Number("limit", find ? 12 : 40, 1, 80);
        var role = args.Text("role") is string requestedRole ? NormalizeRole(requestedRole) : null;
        var name = args.Text("name");
        var exact = args.Flag("exact", true);
        var interactiveOnly = args.Flag("interactive_only", !find);
        var includeBounds = args.Flag("include_bounds");
        var wantTree = !find && args.Text("format") == "tree";
        var scope = $"{(find ? "find" : "observe")}|{rootRef ?? "window"}|{depth}|{limit}|{role}|{name}|{exact}|{interactiveOnly}|{includeBounds}";
        var items = new List<UiItem>();
        var itemIndents = wantTree ? new Dictionary<string, int>() : null;
        var visited = 0;
        var matchesCount = 0;
        var clientControlsCount = 0;
        var pick = find ? args.Text("pick") ?? "all" : "all";
        var rankedFind = find && pick == "all";
        var foldedName = !exact && name != null ? FoldSearchText(name) : null;
        var rankedBuffer = rankedFind
            ? new List<(AutomationElement Element, AutomationElement.CachedSnapshot Snap, string Context, bool More, AncestryChain? Chain, int Order, int Score)>()
            : null;
        var requestedIndex = args.Number("index", 0, 0, 699);
        var complete = true;
        var stopwatch = Stopwatch.StartNew();
        var budgetMs = args.Number("budget_ms", 2500, 200, 5000);
        var queue = new Queue<(AutomationElement Element, int Depth, int Indent, string Context, AncestryChain? Chain)>();
        queue.Enqueue((root, 0, 0, "", rootChain));
        var walker = TreeWalker.ControlViewWalker;
        while (queue.Count != 0)
        {
            if (visited >= 700 || stopwatch.ElapsedMilliseconds > budgetMs) { complete = false; break; }
            var (element, level, indent, context, chain) = queue.Dequeue();
            try
            {
                visited++;
                var snap = element.ReadCached();
                var elementRole = snap.ControlType.ProgrammaticName.Replace("ControlType.", "").ToLowerInvariant();
                var elementName = snap.Name;
                var isInteractive = IsInteractive(snap.ControlType);
                if (level > 0 && !find)
                {
                    var autoId = snap.AutomationId;
                    var isSystemChrome = autoId is "TitleBar" or "Minimize" or "Maximize" or "Restore" or "Close" or "SystemMenuBar"
                        || elementRole is "titlebar" or "menubar"
                        || context.EndsWith("/ System", StringComparison.Ordinal) || context == "System";
                    if (!isSystemChrome && (isInteractive || snap.ControlType == ControlType.Document || (snap.ControlType == ControlType.Text && !string.IsNullOrWhiteSpace(elementName))))
                        clientControlsCount++;
                }
                var roleMatches = role == null || elementRole == role;
                var nameMatches = name == null || (exact ? string.Equals(elementName, name, StringComparison.OrdinalIgnoreCase) : MatchesLoose(elementName, name));
                var child = walker.GetFirstChildCached(element);
                var more = child != null && level >= depth;
                var include = roleMatches && nameMatches && (!find || ExtraFilters(element, args, exact, ref complete)) && (!interactiveOnly || isInteractive || more || level == 0);
                var emittedNode = false;
                if (include)
                {
                    var matchIndex = matchesCount++;
                    var selected = pick switch { "count" => false, "first" => matchIndex == 0, "nth" => matchIndex == requestedIndex, _ => true };
                    if (pick == "last") items.Clear();
                    if (selected)
                    {
                        var resolvedChain = level == 0 && rootEntry == null ? (chain ??= AncestryChainFrom(element, window)) : chain;
                        if (rankedFind)
                        {
                            if (rankedBuffer!.Count < 256)
                            {
                                var visible = !snap.IsOffscreen && !snap.BoundingRectangle.IsEmpty && snap.BoundingRectangle.Width > 0 && snap.BoundingRectangle.Height > 0;
                                var score = (visible ? 1000 : 0) + (snap.IsEnabled ? 500 : 0) + (isInteractive ? 250 : 0);
                                if (name != null)
                                {
                                    if (string.Equals(elementName, name, StringComparison.OrdinalIgnoreCase)) score += 120;
                                    else if (foldedName != null && FoldSearchText(elementName) == foldedName) score += 90;
                                    else if (elementName.StartsWith(name, StringComparison.OrdinalIgnoreCase) || (foldedName is { Length: > 0 } && FoldSearchText(elementName).StartsWith(foldedName, StringComparison.Ordinal))) score += 60;
                                    else if (elementName.Contains(name, StringComparison.OrdinalIgnoreCase)) score += 30;
                                    else score += 10;
                                }
                                rankedBuffer.Add((element, snap, context, more, resolvedChain, matchIndex, score));
                            }
                            else complete = false;
                        }
                        else
                        {
                            if (items.Count == limit) { complete = false; break; }
                            var uiItem = ReadItem(AddRef(window, element, snap, FormatChain(resolvedChain)), element, snap, context, more, window, includeBounds);
                            items.Add(uiItem);
                            if (itemIndents != null) itemIndents[uiItem.Ref] = indent;
                            emittedNode = true;
                        }
                    }
                }
                if (level >= depth) { if (child != null) complete = false; continue; }
                var nextContext = string.IsNullOrWhiteSpace(elementName) || level == 0 ? context : Trim(string.IsNullOrEmpty(context) ? elementName : $"{context} / {elementName}", 200);
                var nextIndent = emittedNode ? Math.Min(indent + 1, 16) : indent;
                var selfPart = $"{snap.RuntimeId}:{snap.ControlTypeId}:{snap.AutomationId}:{snap.Name}";
                var childChain = snap.NativeWindowHandle == window.Handle.ToInt64()
                    ? new AncestryChain(selfPart, null)
                    : new AncestryChain(selfPart, level == 0 && rootEntry == null && chain == null ? AncestryChainFrom(element, window) : chain);
                while (child != null)
                {
                    if (queue.Count + visited >= 700 || stopwatch.ElapsedMilliseconds > budgetMs) { complete = false; break; }
                    queue.Enqueue((child, level + 1, nextIndent, nextContext, childChain));
                    child = walker.GetNextSiblingCached(child);
                }
            }
            catch (ElementNotAvailableException) { complete = false; }
            catch (System.Runtime.InteropServices.COMException) { complete = false; }
            catch (DesktopError error) when (error.Code is "STALE_REF" or "PERMISSION_DENIED") { complete = false; }
        }
        if (rankedFind && rankedBuffer != null)
        {
            if (rankedBuffer.Count > limit) complete = false;
            foreach (var c in rankedBuffer.OrderByDescending(x => x.Score).ThenBy(x => x.Order).Take(limit))
                items.Add(ReadItem(AddRef(window, c.Element, c.Snap, FormatChain(c.Chain)), c.Element, c.Snap, c.Context, c.More, window, includeBounds));
        }
        if (find && pick == "last" && !complete) items.Clear();
        object? ownedPopup = null;
        string? popupTreeBlock = null;
        if (wantTree && rootEntry == null)
        {
            var popupHwnd = FindActiveModalOrOwnedPopup(window);
            if (popupHwnd != IntPtr.Zero && popupHwnd != window.Handle)
            {
                ownedPopup = SummarizePopupWindow(popupHwnd, window, includeControls: true);
                if (ownedPopup != null)
                    popupTreeBlock = FormatOwnedPopupTree(ownedPopup);
            }
        }
        var snapshot = $"s-{epoch}-{++sequence}";
        observations[snapshot] = new(window.Id, scope, complete, items, DateTime.UtcNow);
        var since = args.Text("since");
        if (!find && since != null && observations.TryGetValue(since, out var previous) && previous.WindowId == window.Id && previous.Scope == scope && previous.Complete && complete && DateTime.UtcNow - previous.Created < TimeSpan.FromSeconds(30))
        {
            // Compare by native runtime identity, never by name or screen position.
            string Key(UiItem item) => references[item.Ref].RuntimeId;
            var oldItems = new Dictionary<string, UiItem>();
            var newItems = new Dictionary<string, UiItem>();
            var duplicateKeys = false;
            foreach (var oldItem in previous.Items)
            {
                if (!references.ContainsKey(oldItem.Ref) || !oldItems.TryAdd(Key(oldItem), oldItem)) { duplicateKeys = true; break; }
            }
            if (!duplicateKeys)
            {
                foreach (var newItem in items)
                {
                    if (!newItems.TryAdd(Key(newItem), newItem)) { duplicateKeys = true; break; }
                }
            }
            if (duplicateKeys)
                return new { snapshot, window_id = window.Id, mode = "full", complete, items, tree = wantTree ? FormatUiTree(items, itemIndents, popupTreeBlock) : null, owned_popup = ownedPopup, visited, diff_reset = "Duplicate or expired control identities detected; replace the previous observation." };
            var oldOrder = previous.Items.Select(Key).Where(newItems.ContainsKey);
            var newOrder = items.Select(Key).Where(oldItems.ContainsKey);
            if (!oldOrder.SequenceEqual(newOrder))
                return new { snapshot, window_id = window.Id, mode = "full", complete, items, tree = wantTree ? FormatUiTree(items, itemIndents, popupTreeBlock) : null, owned_popup = ownedPopup, visited, diff_reset = "Control order changed; replace the previous observation." };
            var changed = items.Where(item => !oldItems.TryGetValue(Key(item), out var old) || item with { Ref = "" } != old with { Ref = "" }).ToList();
            var unchanged = items.Where(item => oldItems.TryGetValue(Key(item), out var old) && item with { Ref = "" } == old with { Ref = "" }).ToList();
            var changedKeys = changed.Select(Key).ToHashSet();
            // Keep unchanged refs usable for the next two minutes, and retain those refs in the baseline.
            foreach (var item in unchanged)
            {
                var old = oldItems[Key(item)];
                var entry = references[old.Ref];
                references[old.Ref] = entry with { Expires = DateTime.UtcNow + RefLifetime };
                var index = items.IndexOf(item);
                if (itemIndents != null && itemIndents.Remove(item.Ref, out var savedIndent)) itemIndents[old.Ref] = savedIndent;
                items[index] = item with { Ref = old.Ref };
                references.Remove(item.Ref);
            }
            return new { snapshot, window_id = window.Id, mode = "diff", base_snapshot = since, complete, items = changed, tree = wantTree ? FormatUiTree(changed, itemIndents, popupTreeBlock) : null, owned_popup = ownedPopup, removed = previous.Items.Where(item => !newItems.ContainsKey(Key(item)) || changedKeys.Contains(Key(item))).Select(item => item.Ref).ToArray(), unchanged = unchanged.Count, visited };
        }
        bool? uiaBlind = null;
        string? uiaBlindHint = null;
        if (!find && rootEntry == null && complete && depth >= 3 && limit >= 10 && clientControlsCount == 0 && visited <= 12
            && Native.GetWindowRect(window.Handle, out var obsWinRect) && obsWinRect.Width >= 200 && obsWinRect.Height >= 150)
        {
            uiaBlind = true;
            uiaBlindHint = "Window exposes no client UIA controls (canvas/DirectX/custom UI). Use desktop_read { operation: 'ocr', window_id }, desktop_act { action: 'click_ocr', window_id, text }, or desktop_capture { window_id, annotate: true, include_ocr: true }.";
        }
        return new { snapshot, window_id = window.Id, mode = "full", complete, items, tree = wantTree ? FormatUiTree(items, itemIndents, popupTreeBlock) : null, owned_popup = ownedPopup, visited, uia_blind = uiaBlind, uia_blind_hint = uiaBlindHint, match_count = find ? matchesCount : (int?)null, needs_narrowing = find && (!complete || pick != "count" && items.Count != 1), diff_reset = since != null ? "Baseline missing, incomplete, expired, or scope changed; use this full result." : null };
    }

    private static string FormatUiTree(List<UiItem> items, Dictionary<string, int>? indents, string? popupBlock)
    {
        var sb = new StringBuilder();
        foreach (var item in items)
        {
            var depth = indents != null && indents.TryGetValue(item.Ref, out var d) ? d : 0;
            if (sb.Length > 0) sb.Append('\n');
            if (depth > 0) sb.Append(' ', depth * 2);
            sb.Append('[').Append(item.Ref).Append("] ").Append(item.Role);
            if (!string.IsNullOrEmpty(item.Name))
                sb.Append(" \"").Append(item.Name.Replace("\r", " ").Replace("\n", " ")).Append('"');
            if (item.Value != null)
                sb.Append(" val=\"").Append(Trim(item.Value.Replace("\r", " ").Replace("\n", " "), 80)).Append('"');
            if (depth <= 1 && !string.IsNullOrEmpty(item.Context))
                sb.Append(" in \"").Append(Trim(item.Context, 60)).Append('"');
            var flags = new List<string>();
            if (item.Enabled == false) flags.Add("disabled");
            if (item.Checked == true) flags.Add("checked");
            else if (item.Checked == false) flags.Add("unchecked");
            if (item.Selected == true) flags.Add("selected");
            if (!string.IsNullOrEmpty(item.Expanded)) flags.Add("expanded=" + item.Expanded);
            if (item.Offscreen == true) flags.Add("offscreen");
            if (item.Password == true) flags.Add("password");
            if (item.More == true) flags.Add("more");
            if (flags.Count > 0) sb.Append(" [").Append(string.Join(", ", flags)).Append(']');
        }
        if (!string.IsNullOrEmpty(popupBlock))
        {
            if (sb.Length > 0) sb.Append('\n');
            sb.Append(popupBlock);
        }
        return sb.ToString();
    }

    private static string FormatOwnedPopupTree(object popupSummary)
    {
        try
        {
            var el = JsonSerializer.SerializeToElement(popupSummary, Program.Json);
            var winId = el.Text("window_id") ?? "popup";
            var title = el.Text("title") ?? "";
            var kind = el.Text("surface_kind") ?? "popup";
            var modal = el.Flag("is_modal") ? " [modal]" : "";
            var sb = new StringBuilder();
            sb.Append($"[owned_{kind} {winId}] \"{title}\"{modal}");
            if (el.Text("dialog_text") is { Length: > 0 } dt)
                sb.Append($"\n  text \"{dt.Replace("\r", " ").Replace("\n", " ")}\"");
            if (el.TryGetProperty("controls", out var ctrls) && ctrls.ValueKind == JsonValueKind.Array)
            {
                foreach (var c in ctrls.EnumerateArray())
                    sb.Append($"\n  [{c.Text("ref")}] {c.Text("role")} \"{c.Text("name")}\"");
            }
            return sb.ToString();
        }
        catch { return ""; }
    }

    private static bool IsInteractive(ControlType type)
    {
        return type == ControlType.Button || type == ControlType.Edit || type == ControlType.CheckBox || type == ControlType.ComboBox || type == ControlType.ListItem || type == ControlType.MenuItem || type == ControlType.RadioButton || type == ControlType.TabItem || type == ControlType.TreeItem || type == ControlType.Hyperlink || type == ControlType.Slider || type == ControlType.Spinner || type == ControlType.DataItem || type == ControlType.ScrollBar;
    }

    private static UiItem ReadItem(string reference, AutomationElement element, string context, bool more, WindowEntry window, bool includeBounds)
        => ReadItem(reference, element, element.BuildUpdatedCache().ReadCached(), context, more, window, includeBounds);

    private static UiItem ReadItem(string reference, AutomationElement element, AutomationElement.CachedSnapshot snap, string context, bool more, WindowEntry window, bool includeBounds)
    {
        string? value = null;
        bool? check = null, selected = null;
        string? expanded = null;
        if (!snap.IsPassword && element.TryGetCurrentPattern(ValuePattern.Pattern, out var valuePattern)) value = Trim(((ValuePattern)valuePattern).Current.Value, 180);
        if (element.TryGetCurrentPattern(TogglePattern.Pattern, out var toggle)) check = ((TogglePattern)toggle).Current.ToggleState == ToggleState.On;
        if (element.TryGetCurrentPattern(SelectionItemPattern.Pattern, out var selection)) selected = ((SelectionItemPattern)selection).Current.IsSelected;
        if (element.TryGetCurrentPattern(ExpandCollapsePattern.Pattern, out var expand)) expanded = ((ExpandCollapsePattern)expand).Current.ExpandCollapseState.ToString().ToLowerInvariant();
        ItemBounds? bounds = null;
        if (includeBounds && Native.GetWindowRect(window.Handle, out var rect))
        {
            var area = snap.BoundingRectangle;
            if (!area.IsEmpty) bounds = new((int)area.X - rect.Left, (int)area.Y - rect.Top, (int)area.Width, (int)area.Height);
        }
        var role = snap.ControlType.ProgrammaticName.Replace("ControlType.", "").ToLowerInvariant();
        return new(reference, role, Trim(snap.Name, 180), string.IsNullOrEmpty(context) ? null : context, value, snap.IsEnabled ? null : false, snap.IsOffscreen ? true : null, snap.IsPassword ? true : null, check, selected, expanded, more ? true : null, bounds);
    }

    internal object Act(JsonElement args)
    {
        var action = args.Text("action") ?? throw new DesktopError("INVALID_ARGUMENT", "action is required.");
        SelectCursorAgent(args);
        var timeout = args.Number("timeout_ms", 1800, 0, 5000);
        // Parse and resolve the postcondition before dispatch: malformed expectations never cause input.
        var expectation = args.TryGetProperty("expect", out var expect) ? ValidateExpectation(expect) : (Expectation?)null;
        ElementEntry? target = null;
        WindowEntry window;
        var background = args.Flag("background");
        var windowScopedKey = action is "type_text" or "press_key" or "paste" && !args.TryGetProperty("ref", out _);
        if (action == "focus_window" || action is "click_point" or "mouse_move" or "mouse_wheel" or "drag_point" or "click_mark" or "click_ocr" || windowScopedKey) window = GetWindow(args.Text("window_id"));
        else
        {
            target = Resolve(args.Text("ref"));
            window = target.Window;
            if (args.Text("window_id") is string requested && requested != window.Id) throw new DesktopError("INVALID_ARGUMENT", "Ref belongs to another window.");
        }
        var destinationWindow = action is "drag" or "drag_point" ? DragDestinationWindow(args, window) : null;
        if (expectation != null)
        {
            if (expectation.Ref != null)
            {
                var verifyTarget = Resolve(expectation.Ref);
                if (verifyTarget.Window.Id != window.Id && verifyTarget.Window.Id != destinationWindow?.Id) throw new DesktopError("INVALID_ARGUMENT", "Verification target must belong to the action's source or drag destination window.");
            }
            else if (target == null && expectation.Property != "window_title") throw new DesktopError("INVALID_ARGUMENT", "This expectation needs a ref.");
            // Unsupported readback patterns must fail before the requested action runs.
            _ = ReadExpectation(expectation, target, window);
        }
        var text = args.Text("text", 10000);
        var html = args.Text("html", 20000);
        var key = args.Text("key", 50);
        if ((action == "set_value" || action == "type_text" || action == "paste" || action == "select_text" || action == "click_ocr") && string.IsNullOrEmpty(text) && (action != "set_value" || text == null))
            throw new DesktopError("INVALID_ARGUMENT", "text is required.");
        if (action == "press_key" && key == null) throw new DesktopError("INVALID_ARGUMENT", "key is required.");
        if (target != null && target.Element.Current.IsEnabled && target.Element.Current.IsOffscreen && action != "scroll_into_view" && args.Flag("auto_scroll", true))
        {
            if (target.Element.TryGetCurrentPattern(ScrollItemPattern.Pattern, out var rawScrollItem))
            {
                ((ScrollItemPattern)rawScrollItem).ScrollIntoView();
                ControlPresentation.Delay(80);
                target = Resolve(target.Ref);
            }
        }
        if (target != null && (!target.Element.Current.IsEnabled || (target.Element.Current.IsOffscreen && action != "scroll_into_view")))
        {
            var blockedByModal = !target.Element.Current.IsEnabled && (!Native.IsWindowEnabled(window.Handle) || FindActiveModalOrOwnedPopup(window) != IntPtr.Zero);
            throw new DesktopError("NOT_ACTIONABLE", "Control is disabled or offscreen. Observe its current state.", blockedByModal ? DescribeWindowBlocker(window) : null);
        }
        if (target?.Element.Current.IsPassword == true) throw new DesktopError("PASSWORD_FIELD", "Password fields are excluded from this plugin.");
        Native.RequireInputPrivilege(window.Pid);
        if (target != null && target.ElementPid != window.Pid) Native.RequireInputPrivilege(target.ElementPid);
        if (!background && ControlPresentation.Active && (target != null || windowScopedKey || action is "click_ocr" or "click_mark"))
        {
            if (Native.IsIconic(window.Handle)) Native.ShowWindow(window.Handle, 9);
            if (!Native.ForegroundOwns(window.Handle)) _ = Native.ActivateWindow(window.Handle);
        }
        if (!background && Native.GetWindowRect(window.Handle, out var activeWinRect) && activeWinRect.Width > 0 && activeWinRect.Height > 0)
            ControlPresentation.FocusMonitor(new Rectangle(activeWinRect.Left, activeWinRect.Top, activeWinRect.Width, activeWinRect.Height));

        var scrollDir = action == "scroll" ? args.Text("direction") : null;
        var verb = action == "scroll"
            ? scrollDir switch { "up" => "đang cuộn lên", "down" => "đang cuộn xuống", "left" => "đang cuộn trái", "right" => "đang cuộn phải", _ => "đang cuộn" }
            : ActionVerb(action);
        var captionTarget = action == "press_key"
            ? (string.IsNullOrWhiteSpace(target?.Name) ? key : $"{key} · {target!.Name}")
            : target?.Name;
        var actionCaption = PresentationTheme.ActionCaption(verb, captionTarget);
        var actionCue = action switch
        {
            "scroll" => scrollDir switch { "up" => PointerCue.ScrollUp, "down" => PointerCue.ScrollDown, "left" => PointerCue.ScrollLeft, "right" => PointerCue.ScrollRight, _ => PointerCue.None },
            "type_text" or "set_value" or "clear" or "press_key" or "paste" => PointerCue.TypeKey,
            _ => PointerCue.None
        };

        if (!background && target != null && action != "scroll_into_view")
        {
            var shouldPulse = action is "click" or "check" or "uncheck" or "toggle" or "select" or "expand" or "collapse";
            var isPressable = target.Element.Current.ControlType == ControlType.Button || target.Element.Current.ControlType == ControlType.Hyperlink || target.Element.Current.ControlType == ControlType.MenuItem;
            CursorOverlay.Highlight(target.Element.Current.BoundingRectangle, action is "focus" or "type_text" or "set_value" or "press_key" or "paste" or "select_text", shouldPulse, isPressable, actionCaption, waitGlide: true, cue: actionCue);
            if (CursorOverlay.WaitBeforeAction()) _ = Resolve(target.Ref); // Presentation delays cannot waive the normal identity guard.
        }
        else if (!background && target == null && action is "focus_window" or "type_text" or "press_key" or "paste")
        {
            ControlPresentation.SetActionCaption(actionCaption);
            if (action is "type_text" or "press_key" or "paste")
            {
                var focusRect = ResolveWindowInputHighlight(window);
                if (focusRect is Rectangle fr)
                    _ = ControlPresentation.Approach(fr, null, false, actionCaption, immediate: false, waitGlide: false, cue: PointerCue.TypeKey);
            }
        }
        var observeAfter = args.Text("observe_after") ?? "none";
        var prePulse = observeAfter is "diff" or "snapshot" ? CaptureUiPulse(window, target) : default;
        var delivery = "sent";
        bool? clipboardRestored = null;
        ControlPresentation.Check();
        switch (action)
        {
            case "focus_window":
                if (!Native.ActivateWindow(window.Handle)) throw new DesktopError("FOCUS_DENIED", "Windows did not grant foreground focus.", DescribeWindowBlocker(window));
                break;
            case "click":
                if (background)
                {
                    if (target!.Element.TryGetCurrentPattern(InvokePattern.Pattern, out var bgInvoke)) ((InvokePattern)bgInvoke).Invoke();
                    else if (target.Element.TryGetCurrentPattern(SelectionItemPattern.Pattern, out var bgSelect)) ((SelectionItemPattern)bgSelect).Select();
                    else throw new DesktopError("ACTION_UNSUPPORTED", "Control does not expose a background-safe InvokePattern or SelectionItemPattern. Omit background=true for physical click.");
                }
                else if (args.TryGetProperty("modifiers", out var pointerModifiers) && pointerModifiers.GetArrayLength() > 0
                    || args.Text("button") is "right" or "middle"
                    || args.Number("count", 1, 1, 3) > 1)
                {
                    PhysicalElementAction(args, target!, action);
                }
                else if (ControlPresentation.Active && TryPhysicalClickOnElement(args, target!))
                {
                    // Executed real OS mouse click at the target's verified visible point.
                }
                else if (target!.Element.TryGetCurrentPattern(InvokePattern.Pattern, out var invoke)) ((InvokePattern)invoke).Invoke();
                else LegacyDefaultAction(target);
                break;
            case "clear":
            case "set_value":
                if (action == "clear") text = "";
                if (!target!.Element.TryGetCurrentPattern(ValuePattern.Pattern, out _) && target.Element.TryGetCurrentPattern(RangeValuePattern.Pattern, out var rawRange))
                {
                    var range = (RangeValuePattern)rawRange;
                    if (range.IsReadOnly) throw new DesktopError("READ_ONLY", "Numeric control is read-only.");
                    if (!double.TryParse(text, System.Globalization.NumberStyles.Float, System.Globalization.CultureInfo.InvariantCulture, out var number) || !double.IsFinite(number) || number < range.Minimum || number > range.Maximum) throw new DesktopError("INVALID_ARGUMENT", "Numeric value must be finite and within the control's native range.");
                    if (range.Value == number) delivery = "already_satisfied"; else range.SetValue(number);
                    break;
                }
                var value = RequirePattern<ValuePattern>(target!, ValuePattern.Pattern);
                if (value.Current.IsReadOnly) throw new DesktopError("READ_ONLY", "The field is read-only.");
                if (value.Current.Value == text) delivery = "already_satisfied";
                else value.SetValue(text!);
                break;
            case "check":
            case "uncheck":
            case "toggle":
                var toggle = RequirePattern<TogglePattern>(target!, TogglePattern.Pattern);
                if (action == "toggle") { toggle.Toggle(); break; }
                var desired = action == "check" ? ToggleState.On : ToggleState.Off;
                if (toggle.Current.ToggleState == desired) delivery = "already_satisfied";
                else
                {
                    var seen = new HashSet<ToggleState>();
                    while (toggle.Current.ToggleState != desired && seen.Count < 3)
                    {
                        var previous = toggle.Current.ToggleState;
                        if (!seen.Add(previous)) break;
                        ControlPresentation.Check(); toggle.Toggle();
                        var transition = Stopwatch.StartNew();
                        while (toggle.Current.ToggleState == previous && transition.ElapsedMilliseconds < 500) ControlPresentation.Delay(30);
                        if (toggle.Current.ToggleState == previous) break;
                    }
                    if (toggle.Current.ToggleState != desired) throw new DesktopError("STATE_UNVERIFIED", "Toggle was sent but the requested state was not reached. Observe before another action.", new { delivery = "sent", retry = "observe_first" });
                }
                break;
            case "select":
                if (args.Text("option", 1000) is string option) delivery = SelectOption(target!, option);
                else if (target!.Element.TryGetCurrentPattern(SelectionItemPattern.Pattern, out var item)) ((SelectionItemPattern)item).Select();
                else if (target.Element.Current.ControlType == ControlType.MenuItem && target.Element.TryGetCurrentPattern(InvokePattern.Pattern, out var selectMenu)) ((InvokePattern)selectMenu).Invoke();
                else throw new DesktopError("ACTION_UNSUPPORTED", "Use an item ref, or pass option with a list/combobox container ref.");
                break;
            case "expand": RequirePattern<ExpandCollapsePattern>(target!, ExpandCollapsePattern.Pattern).Expand(); break;
            case "collapse": RequirePattern<ExpandCollapsePattern>(target!, ExpandCollapsePattern.Pattern).Collapse(); break;
            case "scroll_into_view":
                RequirePattern<ScrollItemPattern>(target!, ScrollItemPattern.Pattern).ScrollIntoView();
                ControlPresentation.Delay(60);
                if (!background)
                {
                    var scrolledBounds = target!.Element.Current.BoundingRectangle;
                    if (!scrolledBounds.IsEmpty && scrolledBounds.Width > 0 && scrolledBounds.Height > 0)
                        CursorOverlay.Highlight(scrolledBounds, false, false, false, actionCaption, waitGlide: false);
                }
                break;
            case "scroll":
                var direction = args.Text("direction");
                var amount = args.Text("amount") ?? "small";
                if (direction is not ("up" or "down" or "left" or "right") || amount is not ("small" or "large")) throw new DesktopError("INVALID_ARGUMENT", "Scroll needs a supported direction and amount.");
                var stepsCount = args.Number("steps", 1, 1, 30);
                if (target!.Element.TryGetCurrentPattern(ScrollPattern.Pattern, out var rawScrolling))
                {
                    var increment = amount == "large" ? ScrollAmount.LargeIncrement : ScrollAmount.SmallIncrement;
                    var decrement = amount == "large" ? ScrollAmount.LargeDecrement : ScrollAmount.SmallDecrement;
                    var scrolling = (ScrollPattern)rawScrolling;
                    for (var unit = 0; unit < stepsCount; unit++)
                    {
                        _ = Resolve(target!.Ref, deliveryOnStale: unit > 0 ? "unknown" : "not_sent");
                        ControlPresentation.Check(); scrolling.Scroll(direction == "right" ? increment : direction == "left" ? decrement : ScrollAmount.NoAmount, direction == "down" ? increment : direction == "up" ? decrement : ScrollAmount.NoAmount);
                    }
                }
                else if (background)
                {
                    throw new DesktopError("ACTION_UNSUPPORTED", "Control does not expose ScrollPattern for background=true scroll.");
                }
                else
                {
                    var wheelPt = ElementPoint(target!, true);
                    var stepNotch = (amount == "large" ? 360 : 120) * stepsCount;
                    var vDelta = direction == "up" ? stepNotch : direction == "down" ? -stepNotch : 0;
                    var hDelta = direction == "right" ? stepNotch : direction == "left" ? -stepNotch : 0;
                    Native.WheelAt(wheelPt.X, wheelPt.Y, vDelta, hDelta);
                }
                break;
            case "focus":
                EnsureForeground(window);
                target!.Element.SetFocus();
                break;
            case "paste":
                EnsureForeground(window);
                if (target != null)
                {
                    if (!IsSelfOrDescendantFocus(AutomationElement.FocusedElement, target))
                    {
                        target.Element.SetFocus();
                        ControlPresentation.Delay(35);
                    }
                    if (!IsSelfOrDescendantFocus(AutomationElement.FocusedElement, target) && target.Element.Current.IsKeyboardFocusable)
                        throw new DesktopError("FOCUS_MISMATCH", "Could not focus this ref before paste. Use focus or click first, or pass window_id without ref for custom/canvas UI.");
                }
                var pasteResult = StaDispatcher.Run(() => Native.PasteWithSavedClipboard(text!, html, StaDispatcher.ClipboardOwner, () =>
                {
                    EnsureForeground(window);
                    Native.KeyChord("Ctrl+V");
                    ControlPresentation.Delay(65);
                }));
                clipboardRestored = pasteResult.Restored;
                break;
            case "select_text":
                EnsureForeground(window);
                SelectTextInElement(target!, text!, args.Text("prefix", 500), args.Text("suffix", 500));
                break;
            case "type_text":
            case "press_key":
                EnsureForeground(window);
                if (target != null)
                {
                    var focused = AutomationElement.FocusedElement;
                    if (focused == null || RuntimeId(focused) != target.RuntimeId) throw new DesktopError("FOCUS_MISMATCH", "Focus is not on this ref. Use focus and verify before typing, or pass window_id without ref for custom/canvas UI.");
                }
                if (action == "type_text" && args.TryGetProperty("interval_ms", out _))
                {
                    var interval = args.Number("interval_ms", 1, 1, 2000);
                    var lastFlashTick = Environment.TickCount64;
                    foreach (var rune in text!.EnumerateRunes())
                    {
                        EnsureForeground(window);
                        if (target != null && (AutomationElement.FocusedElement is not AutomationElement typingFocus || RuntimeId(typingFocus) != target.RuntimeId)) throw new DesktopError("FOCUS_CHANGED", "Typing was interrupted after partial delivery because focus changed. Inspect text before continuing.", new { delivery = "unknown" });
                        Native.TypeText(rune.ToString());
                        if (Environment.TickCount64 - lastFlashTick >= 260)
                        {
                            lastFlashTick = Environment.TickCount64;
                            if (target != null)
                            {
                                var tb = target.Element.Current.BoundingRectangle;
                                if (!tb.IsEmpty && tb.Width > 0 && tb.Height > 0)
                                    ControlPresentation.FlashHighlight(Rectangle.FromLTRB((int)tb.Left, (int)tb.Top, (int)tb.Right, (int)tb.Bottom));
                            }
                            ControlPresentation.TriggerCue(PointerCue.TypeKey);
                        }
                        ControlPresentation.Delay(interval);
                    }
                }
                else if (action == "type_text") Native.TypeText(text!); else Native.KeyChord(key!, args.Flag("force"));
                break;
            case "right_click":
            case "double_click":
            case "triple_click":
            case "hover":
            case "drag":
                PhysicalElementAction(args, target!, action);
                break;
            case "click_point":
            case "mouse_move":
            case "mouse_wheel":
            case "drag_point": PointAction(args, window, action); break;
            case "click_mark": ClickMark(args, window); break;
            case "click_ocr": ClickOcr(args, window); break;
            default: throw new DesktopError("INVALID_ARGUMENT", "Unsupported action.");
        }
        if (!background && action is "focus" or "type_text" or "set_value" or "press_key" or "paste" or "select_text") CursorOverlay.Caret(Native.CaretRectangle(window.Handle));
        if (expectation == null)
        {
            var obs = ObserveAfterAction(args, window, target, observeAfter, prePulse, expectationWaited: false, delivery, out var obsErr);
            var spawned = DetectSpawnedSurface(window, prePulse.Foreground);
            return new { delivery, verification = "not_requested", retry = "observe_first", window_id = window.Id, background = background ? true : (bool?)null, clipboard_restored = clipboardRestored, spawned_window = spawned, observation = obs, observation_error = obsErr };
        }
        var timer = Stopwatch.StartNew();
        object? actual = null;
        do
        {
            actual = ReadExpectation(expectation, target, window);
            if (Equals(actual, expectation.Expected))
            {
                var obs = ObserveAfterAction(args, window, target, observeAfter, prePulse, expectationWaited: timer.ElapsedMilliseconds >= 20, delivery, out var obsErr);
                var spawned = DetectSpawnedSurface(window, prePulse.Foreground);
                return new { delivery, verification = "passed", property = expectation.Property, actual = ShortActual(actual), window_id = window.Id, background = background ? true : (bool?)null, clipboard_restored = clipboardRestored, spawned_window = spawned, observation = obs, observation_error = obsErr };
            }
            if (timer.ElapsedMilliseconds >= timeout) break;
            ControlPresentation.Delay(70);
        } while (true);
        var failedObs = ObserveAfterAction(args, window, target, observeAfter, prePulse, expectationWaited: true, delivery, out var failedObsErr);
        var failedSpawned = DetectSpawnedSurface(window, prePulse.Foreground);
        return new { delivery, verification = "failed", property = expectation.Property, actual = ShortActual(actual), reason = "Postcondition was not observed before timeout. Do not repeat input without reading current state.", retry = "observe_first", window_id = window.Id, background = background ? true : (bool?)null, clipboard_restored = clipboardRestored, spawned_window = failedSpawned, observation = failedObs, observation_error = failedObsErr };
    }

    private static bool IsSelfOrDescendantFocus(AutomationElement? focused, ElementEntry target)
    {
        if (focused == null) return false;
        try
        {
            for (var cur = focused; cur != null; cur = TreeWalker.ControlViewWalker.GetParent(cur))
            {
                if (RuntimeId(cur) == target.RuntimeId) return true;
                if (cur.Current.NativeWindowHandle == target.Window.Handle.ToInt64()) break;
            }
        }
        catch { }
        return false;
    }

    private static void SelectTextInElement(ElementEntry target, string text, string? prefix, string? suffix)
    {
        var fullQuery = (prefix ?? "") + text + (suffix ?? "");
        if (target.Element.TryGetCurrentPattern(TextPattern.Pattern, out var rawTp))
        {
            var tp = (TextPattern)rawTp;
            var docRange = tp.DocumentRange;
            var found = docRange.FindText(fullQuery, false, false) ?? docRange.FindText(fullQuery, false, true);
            if (found == null)
                throw new DesktopError("TARGET_NOT_FOUND", "Requested text span was not found in this control.", new { delivery = "not_sent" });
            if (!string.IsNullOrEmpty(prefix))
                found.MoveEndpointByUnit(TextPatternRangeEndpoint.Start, TextUnit.Character, prefix.Length);
            if (!string.IsNullOrEmpty(suffix))
                found.MoveEndpointByUnit(TextPatternRangeEndpoint.End, TextUnit.Character, -suffix.Length);
            target.Element.SetFocus();
            found.Select();
            return;
        }
        var hwnd = new IntPtr(target.Element.Current.NativeWindowHandle);
        if (hwnd != IntPtr.Zero && target.Element.TryGetCurrentPattern(ValuePattern.Pattern, out var rawVp))
        {
            var val = ((ValuePattern)rawVp).Current.Value ?? "";
            var idx = val.IndexOf(fullQuery, StringComparison.Ordinal);
            if (idx < 0) idx = val.IndexOf(fullQuery, StringComparison.OrdinalIgnoreCase);
            if (idx < 0)
                throw new DesktopError("TARGET_NOT_FOUND", "Requested text span was not found in this edit control.", new { delivery = "not_sent" });
            var start = idx + (prefix?.Length ?? 0);
            var end = start + text.Length;
            target.Element.SetFocus();
            _ = Native.SendMessage(hwnd, 0x00B1 /* EM_SETSEL */, new IntPtr(start), new IntPtr(end));
            return;
        }
        throw new DesktopError("ACTION_UNSUPPORTED", "Control does not expose UIA TextPattern or Win32 edit selection.", new { delivery = "not_sent" });
    }

    private readonly record struct UiPulse(IntPtr Foreground, string Title, string FocusedId, string TargetStamp);

    private static Rectangle? ResolveWindowInputHighlight(WindowEntry window)
    {
        try
        {
            if (Native.CaretRectangle(window.Handle) is System.Windows.Rect caret && caret.Width >= 0 && caret.Height > 0)
                return new Rectangle((int)caret.Left - 8, (int)caret.Top - 4, Math.Max(24, (int)caret.Width + 16), Math.Max(22, (int)caret.Height + 8));
            if (AutomationElement.FocusedElement is AutomationElement focused && focused.Current.ProcessId == window.Pid)
            {
                var b = focused.Current.BoundingRectangle;
                if (!b.IsEmpty && b.Width > 4 && b.Height > 4 && Native.GetWindowRect(window.Handle, out var wr)
                    && (b.Width < wr.Width - 16 || b.Height < wr.Height - 16))
                {
                    return Rectangle.FromLTRB((int)b.Left, (int)b.Top, (int)b.Right, (int)b.Bottom);
                }
            }
        }
        catch { }
        return null;
    }

    private static UiPulse CaptureUiPulse(WindowEntry window, ElementEntry? target)
    {
        var fg = Native.GetForegroundWindow();
        var tb = new StringBuilder(256);
        if (Native.IsWindow(window.Handle)) Native.GetWindowText(window.Handle, tb, tb.Capacity);
        var focusedId = "";
        try { if (AutomationElement.FocusedElement is AutomationElement f) focusedId = RuntimeId(f); } catch { }
        var stamp = "";
        if (target != null)
        {
            try
            {
                var cur = target.Element.Current;
                var val = !cur.IsPassword && target.Element.TryGetCurrentPattern(ValuePattern.Pattern, out var vp) ? Trim(((ValuePattern)vp).Current.Value, 80) : "";
                var tog = target.Element.TryGetCurrentPattern(TogglePattern.Pattern, out var tp) ? ((TogglePattern)tp).Current.ToggleState.ToString() : "";
                var exp = target.Element.TryGetCurrentPattern(ExpandCollapsePattern.Pattern, out var ep) ? ((ExpandCollapsePattern)ep).Current.ExpandCollapseState.ToString() : "";
                stamp = $"{cur.Name}|{cur.IsEnabled}|{val}|{tog}|{exp}";
            }
            catch { stamp = "unavailable"; }
        }
        return new UiPulse(fg, tb.ToString(), focusedId, stamp);
    }

    private static void WaitForUiSettle(WindowEntry window, ElementEntry? target, UiPulse prePulse, int settleMs, bool expectationWaited, bool explicitSettle, string delivery)
    {
        if (settleMs <= 0) return;
        if (delivery == "already_satisfied") { ControlPresentation.Delay(Math.Min(settleMs, 20)); return; }
        if (expectationWaited && !explicitSettle) { ControlPresentation.Delay(Math.Min(settleMs, 25)); return; }
        if (explicitSettle) { ControlPresentation.Delay(settleMs); return; }

        // Default settle_ms (120ms): if focus/title/foreground moved (e.g. popup/dialog opened), wait until 2 slices stabilize; otherwise honor the 120ms budget so sibling async state updates complete.
        var sw = Stopwatch.StartNew();
        var previous = CaptureUiPulse(window, target);
        var quietSlices = 0;
        while (sw.ElapsedMilliseconds < settleMs)
        {
            var slice = (int)Math.Min(25, settleMs - sw.ElapsedMilliseconds);
            if (slice <= 0) break;
            ControlPresentation.Delay(slice);
            var current = CaptureUiPulse(window, target);
            if (current.Foreground != prePulse.Foreground && current == previous && sw.ElapsedMilliseconds >= 60)
            {
                quietSlices++;
                if (quietSlices >= 2) break;
            }
            else quietSlices = 0;
            previous = current;
        }
    }

    private object? ObserveAfterAction(JsonElement args, WindowEntry window, ElementEntry? target, string observeAfter, UiPulse prePulse, bool expectationWaited, string delivery, out string? errorCode)
    {
        errorCode = null;
        if (observeAfter is not ("diff" or "snapshot")) return null;
        var explicitSettle = args.TryGetProperty("settle_ms", out _);
        var settle = args.Number("settle_ms", 120, 0, 1500);
        if (settle > 0) WaitForUiSettle(window, target, prePulse, settle, expectationWaited, explicitSettle, delivery);
        try
        {
            string? baselineKey = null;
            int depth = 5, limit = 40;
            bool interactiveOnly = true, includeBounds = false;
            if (observeAfter == "diff")
            {
                var match = observations
                    .Where(pair =>
                    {
                        if (pair.Value.WindowId != window.Id || !pair.Value.Complete || !pair.Value.Scope.StartsWith("observe|window|", StringComparison.Ordinal)) return false;
                        var p = pair.Value.Scope.Split('|');
                        return p.Length == 9 && p[4] == "" && p[5] == "" && p[6] == "True";
                    })
                    .OrderByDescending(pair => pair.Value.Created)
                    .FirstOrDefault();
                if (match.Key != null)
                {
                    var parts = match.Value.Scope.Split('|');
                    if (int.TryParse(parts[2], out var d) && int.TryParse(parts[3], out var l)
                        && bool.TryParse(parts[7], out var io) && bool.TryParse(parts[8], out var ib))
                    {
                        baselineKey = match.Key; depth = d; limit = l; interactiveOnly = io; includeBounds = ib;
                    }
                }
            }
            var obsArgs = baselineKey != null
                ? JsonSerializer.SerializeToElement(new { window_id = window.Id, depth, limit, interactive_only = interactiveOnly, include_bounds = includeBounds, since = baselineKey }, Program.Json)
                : JsonSerializer.SerializeToElement(new { window_id = window.Id, depth, limit, interactive_only = interactiveOnly, include_bounds = includeBounds }, Program.Json);
            return Observe(obsArgs, false);
        }
        catch (DesktopError err) when (err.Code is "WINDOW_NOT_FOUND" or "WINDOW_MINIMIZED" or "WINDOW_CHANGED")
        {
            errorCode = err.Code;
            return null;
        }
    }

    private static T RequirePattern<T>(ElementEntry entry, AutomationPattern pattern) where T : class
    {
        if (!entry.Element.TryGetCurrentPattern(pattern, out var result)) throw new DesktopError("ACTION_UNSUPPORTED", "The control does not support this semantic action.");
        return (T)result;
    }
    private void EnsureForeground(WindowEntry window)
    {
        if (!Native.ForegroundOwns(window.Handle))
            throw new DesktopError("WINDOW_NOT_FOREGROUND", "Use focus_window explicitly before physical input or capture.", DescribeWindowBlocker(window));
    }
    private static string ActionVerb(string action) => action switch
    {
        "click" or "click_point" or "click_mark" or "click_ocr" => "đang bấm",
        "right_click" => "đang chuột phải",
        "double_click" => "đang nháy đúp",
        "triple_click" => "đang nháy ba",
        "hover" or "mouse_move" => "đang di chuột",
        "drag" or "drag_point" => "đang kéo thả",
        "set_value" or "type_text" => "đang nhập liệu",
        "paste" => "đang dán nội dung",
        "select_text" => "đang chọn văn bản",
        "clear" => "đang xóa nội dung",
        "check" or "uncheck" or "toggle" => "đang bật/tắt",
        "select" => "đang chọn",
        "expand" or "collapse" => "đang mở/đóng",
        "scroll" or "scroll_into_view" or "mouse_wheel" => "đang cuộn",
        "press_key" => "đang nhấn phím",
        "focus" or "focus_window" => "đang chuyển tiêu điểm",
        _ => "đang thao tác"
    };
    private static object? ShortActual(object? actual) => actual is string text ? Trim(text, 180) : actual;
    private sealed record Expectation(string? Ref, string Property, object Expected);
    private Expectation ValidateExpectation(JsonElement expect)
    {
        var property = expect.Text("property") ?? throw new DesktopError("INVALID_ARGUMENT", "Expectation property is required.");
        if (!new[] { "value", "name", "checked", "selected", "expanded", "exists", "focused", "window_title" }.Contains(property)) throw new DesktopError("INVALID_ARGUMENT", "Unsupported expectation property.");
        if (!expect.TryGetProperty("equals", out var equal)) throw new DesktopError("INVALID_ARGUMENT", "Expectation equals is required.");
        var boolean = property is "checked" or "selected" or "exists" or "focused";
        object expected;
        if (boolean && equal.ValueKind is JsonValueKind.True or JsonValueKind.False) expected = equal.GetBoolean();
        else if (!boolean && equal.ValueKind == JsonValueKind.String && (equal.GetString()?.Length ?? 0) <= 10000) expected = equal.GetString()!;
        else throw new DesktopError("INVALID_ARGUMENT", "Expectation equals has the wrong type or length.");
        return new(expect.Text("ref"), property, expected);
    }
    private object? ReadExpectation(Expectation expect, ElementEntry? defaultTarget, WindowEntry window)
    {
        try
        {
            if (expect.Property == "exists") return ElementExists(expect.Ref ?? defaultTarget?.Ref ?? "");
            if (expect.Property == "window_title")
            {
                if (expect.Ref != null) window = Resolve(expect.Ref, false).Window;
                var buffer = new StringBuilder(1024);
                Native.GetWindowText(window.Handle, buffer, buffer.Capacity);
                return buffer.ToString();
            }
            var target = expect.Ref != null ? Resolve(expect.Ref, false) : Resolve(defaultTarget?.Ref, false);
            var element = target.Element;
            return expect.Property switch
            {
                "exists" => true,
                "focused" => AutomationElement.FocusedElement is AutomationElement focused && RuntimeId(focused) == target.RuntimeId,
                "name" => element.Current.Name,
                "value" => element.Current.IsPassword ? null : ReadValue(target),
                "checked" => RequirePattern<TogglePattern>(target, TogglePattern.Pattern).Current.ToggleState == ToggleState.On,
                "selected" => RequirePattern<SelectionItemPattern>(target, SelectionItemPattern.Pattern).Current.IsSelected,
                "expanded" => RequirePattern<ExpandCollapsePattern>(target, ExpandCollapsePattern.Pattern).Current.ExpandCollapseState.ToString().ToLowerInvariant(),
                _ => null
            };
        }
        catch (ElementNotAvailableException) { return expect.Property == "exists" ? false : null; }
        catch (DesktopError ex) when (ex.Code is "STALE_REF" or "WINDOW_NOT_FOUND" or "WINDOW_CHANGED") { return null; }
    }

    internal object Capture(JsonElement args)
    {
        if (args.Text("display_id") is string displayId) return CaptureDisplay(args, displayId);
        var window = GetWindow(args.Text("window_id"));
        var mode = args.Text("mode") ?? "window";
        if (mode is not ("window" or "screen")) throw new DesktopError("INVALID_ARGUMENT", "Capture mode must be window or screen.");
        if (mode == "screen") EnsureForeground(window);
        if (Native.IsIconic(window.Handle) || !Native.GetWindowRect(window.Handle, out var rect) || rect.Width <= 0 || rect.Height <= 0) throw new DesktopError("CAPTURE_UNAVAILABLE", "Window is minimized or has no capture area.");
        var frameRect = mode == "window" ? WindowCapture.Bounds(window.Handle) : rect;
        var visible = new Rectangle(frameRect.Left, frameRect.Top, frameRect.Width, frameRect.Height);
        if (mode == "screen") visible = Rectangle.Intersect(visible, System.Windows.Forms.SystemInformation.VirtualScreen);
        if (visible.Width <= 0 || visible.Height <= 0) throw new DesktopError("CAPTURE_UNAVAILABLE", "Window is outside the visible desktop.");
        if ((long)visible.Width * visible.Height > 16000000) throw new DesktopError("CAPTURE_TOO_LARGE", "Choose a smaller window.");
        using var raw = mode == "window" ? WindowCapture.Capture(window.Handle) : new Bitmap(visible.Width, visible.Height, PixelFormat.Format32bppArgb);
        if (mode == "screen") { using var graphics = Graphics.FromImage(raw); graphics.CopyFromScreen(visible.Location, System.Drawing.Point.Empty, visible.Size); }
        else visible.Size = raw.Size;
        var fullSource = visible;
        if (args.TryGetProperty("region", out var region))
        {
            var x = region.Number("x", 0, 0, 32768);
            var y = region.Number("y", 0, 0, 32768);
            var width = region.Number("width", 0, 1, 8192);
            var height = region.Number("height", 0, 1, 8192);
            var crop = new Rectangle(rect.Left + x, rect.Top + y, width, height);
            if (!visible.Contains(crop)) throw new DesktopError("INVALID_ARGUMENT", "Capture region must be inside the visible window rectangle.");
            visible = crop;
        }
        if ((long)visible.Width * visible.Height > 16000000) throw new DesktopError("CAPTURE_TOO_LARGE", "Choose a smaller capture region.");
        var maxDimension = args.Number("max_dimension", 1000, 200, 1600);
        using var bitmap = raw.Clone(new Rectangle(visible.X - fullSource.X, visible.Y - fullSource.Y, visible.Width, visible.Height), raw.PixelFormat);
        var scale = Math.Min(1.0, (double)maxDimension / Math.Max(bitmap.Width, bitmap.Height));
        var imageWidth = Math.Max(1, (int)Math.Round(bitmap.Width * scale));
        var imageHeight = Math.Max(1, (int)Math.Round(bitmap.Height * scale));
        var annotate = args.Flag("annotate");
        var includeOcr = annotate && args.Flag("include_ocr");
        var ocrLang = args.Text("language", 40);
        var maxMarks = args.Number("max_marks", 40, 1, 60);
        List<MarkEntry>? marksList = null;
        object[]? publicMarks = null;
        LocalOcr.OcrScanResult? preResizedOcr = includeOcr ? LocalOcr.RecognizeBitmap(bitmap, visible, ocrLang, 4000) : null;
        using var stream = new MemoryStream();
        if (imageWidth == bitmap.Width && imageHeight == bitmap.Height)
        {
            if (annotate) (marksList, publicMarks) = CollectAndAnnotateMarks(bitmap, window, visible, maxMarks, preResizedOcr);
            bitmap.Save(stream, ImageFormat.Png);
        }
        else
        {
            using var resized = new Bitmap(bitmap, imageWidth, imageHeight);
            if (annotate) (marksList, publicMarks) = CollectAndAnnotateMarks(resized, window, visible, maxMarks, preResizedOcr);
            resized.Save(stream, ImageFormat.Png);
        }
        if (!Native.GetWindowRect(window.Handle, out var after) || !SameRect(rect, after)) throw new DesktopError("WINDOW_CHANGED", "Window geometry changed during capture. Capture again.");
        var id = $"c-{epoch}-{++sequence}";
        var captureRect = new Native.Rect { Left = visible.Left, Top = visible.Top, Right = visible.Right, Bottom = visible.Bottom };
        captures[id] = new(window, captureRect, imageWidth, imageHeight, DateTime.UtcNow, Marks: marksList, OcrScan: preResizedOcr);
        windowGeometry[id] = rect;
        return new { capture_id = id, window_id = window.Id, mode, width = imageWidth, height = imageHeight, source_region = new { x = visible.Left - rect.Left, y = visible.Top - rect.Top, width = visible.Width, height = visible.Height }, expires_in_ms = 10000, marks = publicMarks, image = Convert.ToBase64String(stream.ToArray()), note = mode == "window" ? "Window pixels from Windows.Graphics.Capture, including when occluded. Physical input still requires foreground and an unobscured point." : "Visible screen pixels; overlays can appear. Point clicks use image coordinates, require foreground, and consume this capture." };
    }

    private Native.Point CapturePoint(JsonElement args, WindowEntry window)
    {
        var id = args.Text("capture_id");
        var point = MapCapturePoint(id, window, args.Number("x", -1, 0, 1599), args.Number("y", -1, 0, 1599), true);
        ConsumeCapture(id!);
        return point;
    }
    private void ConsumeCapture(string id) { captures.Remove(id); windowGeometry.Remove(id); }
    private Native.Point MapCapturePoint(string? id, WindowEntry window, int x, int y, bool foreground)
    {
        if (id == null || !captures.TryGetValue(id, out var capture) || capture.Window != null && capture.Window.Id != window.Id || DateTime.UtcNow - capture.Created > TimeSpan.FromSeconds(10)) throw new DesktopError("STALE_CAPTURE", "Capture is missing, expired, used, or belongs to another window. Capture again.");
        if (foreground) EnsureForeground(window);
        if (!Native.GetWindowRect(window.Handle, out var current)) throw new DesktopError("WINDOW_CHANGED", "Window geometry is unavailable.");
        Native.Rect original;
        if (capture.Window != null)
        {
            if (!windowGeometry.TryGetValue(id, out original) || !SameRect(current, original)) throw new DesktopError("WINDOW_CHANGED", "Window moved or resized after capture. Capture again.");
        }
        else
        {
            var display = System.Windows.Forms.Screen.AllScreens.FirstOrDefault(item => item.DeviceName == capture.DisplayId);
            if (display == null || !windowGeometry.TryGetValue(id, out var displayBounds) || display.Bounds.Left != displayBounds.Left || display.Bounds.Top != displayBounds.Top || display.Bounds.Width != displayBounds.Width || display.Bounds.Height != displayBounds.Height) throw new DesktopError("DISPLAY_CHANGED", "Display geometry changed. Capture again.");
            if (capture.WindowBounds == null || !capture.WindowBounds.TryGetValue(window.Id, out original) || !SameRect(current, original)) throw new DesktopError("WINDOW_CHANGED", "Selected window was not in this display capture or its geometry changed. Capture again.");
        }
        if (x < 0 || y < 0 || x >= capture.ImageWidth || y >= capture.ImageHeight) throw new DesktopError("INVALID_ARGUMENT", "Point must be inside the returned image.");
        var screenX = capture.Rect.Left + (int)((x + 0.5) * capture.Rect.Width / capture.ImageWidth);
        var screenY = capture.Rect.Top + (int)((y + 0.5) * capture.Rect.Height / capture.ImageHeight);
        var hit = Native.GetAncestor(Native.WindowFromPoint(new Native.Point(screenX, screenY)), 2);
        if (hit != window.Handle) throw new DesktopError("POINT_OBSCURED", "The point is covered by another window. Capture the current UI again.", DescribeWindowBlocker(window, hit));
        return new Native.Point(screenX, screenY);
    }
    private readonly Dictionary<string, Native.Rect> windowGeometry = new();
    private static bool SameRect(Native.Rect a, Native.Rect b) => a.Left == b.Left && a.Top == b.Top && a.Right == b.Right && a.Bottom == b.Bottom;

    private void Prune()
    {
        var now = DateTime.UtcNow;
        foreach (var token in watches.Where(pair => now - pair.Value.Created > TimeSpan.FromMinutes(1)).Select(pair => pair.Key).ToArray()) RemoveWatch(token);
        foreach (var key in references.Where(pair => pair.Value.Expires < now).Select(pair => pair.Key).ToArray()) references.Remove(key);
        foreach (var key in observations.Where(pair => now - pair.Value.Created > TimeSpan.FromSeconds(30)).Select(pair => pair.Key).ToArray()) observations.Remove(key);
        foreach (var key in captures.Where(pair => now - pair.Value.Created > TimeSpan.FromSeconds(10)).Select(pair => pair.Key).ToArray()) { captures.Remove(key); windowGeometry.Remove(key); }
        if (references.Count > 4000) { references.Clear(); observations.Clear(); }
        if (observations.Count > 16) observations.Remove(observations.Keys.First());
        if (captures.Count > 8) { var key = captures.Keys.First(); captures.Remove(key); windowGeometry.Remove(key); }
        var tick = Environment.TickCount64;
        foreach (var pid in processStartCache.Where(pair => tick - pair.Value.CheckedAt >= 5000).Select(pair => pair.Key).ToArray()) processStartCache.Remove(pid);
    }
}
