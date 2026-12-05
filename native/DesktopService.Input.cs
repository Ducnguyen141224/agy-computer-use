using System.Diagnostics;
using System.Text;
using System.Text.Json;
using System.Windows.Automation;

namespace AgyComputerUse;

internal sealed partial class DesktopService
{
    private static void LegacyDefaultAction(ElementEntry target)
    {
        var area = target.Element.Current.BoundingRectangle;
        if (area.IsEmpty) throw new DesktopError("ACTION_UNSUPPORTED", "Control has neither InvokePattern nor usable legacy geometry.");
        var point = new Native.Point((int)(area.X + area.Width / 2), (int)(area.Y + area.Height / 2));
        // A legacy action is used only when the visible point resolves to this exact UIA control.
        var underPoint = AutomationElement.FromPoint(new System.Windows.Point(point.X, point.Y));
        if (RuntimeId(underPoint) != target.RuntimeId || Native.GetAncestor(Native.WindowFromPoint(point), 2) != target.Window.Handle)
            throw new DesktopError("ACTION_UNSUPPORTED", "Legacy fallback could not prove the target at its visible point. Observe before choosing physical input.");
        if (Native.AccessibleObjectFromPoint(point, out var accessible, out var child) != 0 || accessible == null)
            throw new DesktopError("ACTION_UNSUPPORTED", "No legacy accessibility primary action was available.");
        try
        {
            if (accessible.get_accName(child) != target.Element.Current.Name || string.IsNullOrWhiteSpace(accessible.get_accDefaultAction(child)))
                throw new DesktopError("ACTION_UNSUPPORTED", "Legacy target identity or default action could not be proven.");
            accessible.accDoDefaultAction(child);
        }
        finally { if (System.Runtime.InteropServices.Marshal.IsComObject(accessible)) System.Runtime.InteropServices.Marshal.ReleaseComObject(accessible); }
    }

    private static bool IsOwnedByWindow(IntPtr candidate, IntPtr owner)
    {
        if (candidate == IntPtr.Zero || owner == IntPtr.Zero || candidate == owner) return false;
        var cur = Native.GetOwnedWindow(candidate, 4);
        for (var depth = 0; cur != IntPtr.Zero && depth < 12; depth++, cur = Native.GetOwnedWindow(cur, 4))
            if (cur == owner) return true;
        return false;
    }

    private object? SummarizePopupWindow(IntPtr hwnd, WindowEntry? referenceTarget, bool includeControls)
    {
        if (hwnd == IntPtr.Zero || hwnd == CursorOverlay.WindowHandle || ControlPresentation.OwnsWindow(hwnd) || !Native.IsWindow(hwnd)) return null;
        try
        {
            var entry = RegisterWindow(hwnd);
            var titleBuf = new StringBuilder(512);
            Native.GetWindowText(hwnd, titleBuf, titleBuf.Capacity);
            var clsBuf = new StringBuilder(128);
            Native.GetClassName(hwnd, clsBuf, clsBuf.Capacity);
            var kind = SurfaceKind(hwnd, entry.Pid);
            var ownedByTarget = referenceTarget != null && IsOwnedByWindow(hwnd, referenceTarget.Handle);
            var isModal = ownedByTarget && referenceTarget != null && !Native.IsWindowEnabled(referenceTarget.Handle);

            List<object>? controls = null;
            string? dialogText = null;
            if (includeControls && Native.IsWindowVisible(hwnd) && !Native.IsIconic(hwnd))
            {
                controls = new List<object>();
                var sw = Stopwatch.StartNew();
                var visited = 0;
                try
                {
                    var root = AutomationElement.FromHandleBuildCache(hwnd);
                    var queue = new Queue<(AutomationElement El, int Depth)>();
                    queue.Enqueue((root, 0));
                    var walker = TreeWalker.ControlViewWalker;
                    while (queue.Count > 0 && visited < 80 && sw.ElapsedMilliseconds < 65)
                    {
                        var (el, level) = queue.Dequeue();
                        visited++;
                        var snap = el.ReadCached();
                        if (level > 0 && !snap.IsOffscreen && !snap.IsPassword)
                        {
                            var role = snap.ControlType.ProgrammaticName.Replace("ControlType.", "").ToLowerInvariant();
                            if (dialogText == null && snap.ControlType == ControlType.Text && !string.IsNullOrWhiteSpace(snap.Name))
                                dialogText = Trim(snap.Name, 200);
                            if (controls.Count < 6 && snap.IsEnabled && IsInteractive(snap.ControlType))
                            {
                                var r = AddRef(entry, el, snap, Ancestry(el, entry));
                                controls.Add(new { @ref = r, role, name = Trim(snap.Name, 100) });
                            }
                        }
                        if (level >= 4) continue;
                        var child = walker.GetFirstChildCached(el);
                        while (child != null && queue.Count + visited < 80)
                        {
                            queue.Enqueue((child, level + 1));
                            child = walker.GetNextSiblingCached(child);
                        }
                    }
                }
                catch { }
            }

            return new
            {
                window_id = entry.Id,
                app = ProcessName(entry.Pid),
                pid = entry.Pid,
                title = Trim(titleBuf.ToString(), 160),
                class_name = clsBuf.ToString(),
                surface_kind = kind,
                is_modal = isModal,
                owned_by_target = ownedByTarget,
                dialog_text = dialogText,
                controls = controls is { Count: > 0 } ? controls.ToArray() : null
            };
        }
        catch { return null; }
    }

    private IntPtr FindActiveModalOrOwnedPopup(WindowEntry targetWindow)
    {
        IntPtr found = IntPtr.Zero;
        var fg = Native.GetForegroundWindow();
        if (fg != IntPtr.Zero && fg != targetWindow.Handle && !ControlPresentation.OwnsWindow(fg) && fg != CursorOverlay.WindowHandle)
        {
            Native.GetWindowThreadProcessId(fg, out var fgPid);
            if (IsOwnedByWindow(fg, targetWindow.Handle) || ((int)fgPid == targetWindow.Pid && SurfaceKind(fg, (int)fgPid) is "dialog" or "menu"))
                return fg;
        }
        Native.EnumerateAllWindows((hwnd, _) =>
        {
            if (hwnd == targetWindow.Handle || hwnd == CursorOverlay.WindowHandle || ControlPresentation.OwnsWindow(hwnd) || !Native.IsWindowVisible(hwnd) || Native.IsCloaked(hwnd)) return true;
            if (IsOwnedByWindow(hwnd, targetWindow.Handle)) { found = hwnd; return false; }
            return true;
        }, IntPtr.Zero);
        return found;
    }

    private object DescribeWindowBlocker(WindowEntry targetWindow, IntPtr? coveringHwnd = null, string delivery = "not_sent")
    {
        var windowDisabled = !Native.IsWindowEnabled(targetWindow.Handle);
        var modalHwnd = FindActiveModalOrOwnedPopup(targetWindow);
        var fg = Native.GetForegroundWindow();
        var modalSummary = modalHwnd != IntPtr.Zero ? SummarizePopupWindow(modalHwnd, targetWindow, includeControls: true) : null;
        var coveringSummary = coveringHwnd is IntPtr cov && cov != IntPtr.Zero && cov != modalHwnd
            ? SummarizePopupWindow(cov, targetWindow, includeControls: cov != IntPtr.Zero && IsOwnedByWindow(cov, targetWindow.Handle))
            : null;
        var fgSummary = fg != IntPtr.Zero && fg != targetWindow.Handle && fg != modalHwnd && fg != (coveringHwnd ?? IntPtr.Zero)
            ? SummarizePopupWindow(fg, targetWindow, includeControls: false)
            : null;

        return new
        {
            delivery,
            target_window_id = targetWindow.Id,
            target_window_disabled = windowDisabled,
            modal_dialog = modalSummary,
            covering_window = coveringSummary,
            foreground_window = fgSummary
        };
    }

    private object? DetectSpawnedSurface(WindowEntry targetWindow, IntPtr previousForeground)
    {
        var fg = Native.GetForegroundWindow();
        if (fg == IntPtr.Zero || fg == targetWindow.Handle || fg == previousForeground || ControlPresentation.OwnsWindow(fg) || fg == CursorOverlay.WindowHandle)
            return null;
        if (!Native.IsWindowVisible(fg) || Native.IsCloaked(fg)) return null;
        Native.GetWindowThreadProcessId(fg, out var pid);
        if (!IsOwnedByWindow(fg, targetWindow.Handle) && (int)pid != targetWindow.Pid) return null;
        return SummarizePopupWindow(fg, targetWindow, includeControls: true);
    }

    private object DescribeControlBlocker(WindowEntry window, AutomationElement? rawHit, Native.Point point)
    {
        object? coveringControl = null;
        object? blockingSurface = null;
        if (rawHit != null)
        {
            try
            {
                var cur = rawHit.Current;
                if (cur.ProcessId == window.Pid && !cur.IsPassword)
                {
                    var role = cur.ControlType.ProgrammaticName.Replace("ControlType.", "").ToLowerInvariant();
                    var r = AddRef(window, rawHit);
                    coveringControl = new { @ref = r, role, name = Trim(cur.Name, 120), automation_id = string.IsNullOrEmpty(cur.AutomationId) ? null : cur.AutomationId };
                }
                var anc = rawHit;
                for (var d = 0; anc != null && d < 24; d++, anc = TreeWalker.ControlViewWalker.GetParent(anc))
                {
                    var kind = EmbeddedSurfaceKind(anc);
                    if (kind != null)
                    {
                        var ac = anc.Current;
                        blockingSurface = new { kind, name = Trim(ac.Name, 120), root_ref = AddRef(window, anc) };
                        break;
                    }
                    if (anc.Current.NativeWindowHandle == window.Handle.ToInt64()) break;
                }
            }
            catch { }
        }
        return new
        {
            delivery = "not_sent",
            x = point.X,
            y = point.Y,
            window_id = window.Id,
            covering_control = coveringControl,
            blocking_surface = blockingSurface
        };
    }

    private Native.Point ElementPoint(ElementEntry entry, bool foreground = true, bool mintBlockerRefs = true)
    {
        if (foreground) EnsureForeground(entry.Window);
        var bounds = entry.Element.Current.BoundingRectangle;
        if (bounds.IsEmpty || bounds.Width <= 0 || bounds.Height <= 0) throw new DesktopError("NOT_ACTIONABLE", "Control has no visible bounding rectangle.");
        var point = new Native.Point((int)(bounds.X + bounds.Width / 2), (int)(bounds.Y + bounds.Height / 2));
        CheckPoint(entry.Window, point, foreground);
        var rawHit = AutomationElement.FromPoint(new System.Windows.Point(point.X, point.Y));
        var hit = rawHit;
        var matches = false;
        for (var depth = 0; hit != null && depth < 64; depth++, hit = TreeWalker.ControlViewWalker.GetParent(hit))
            if (RuntimeId(hit) == entry.RuntimeId) { matches = true; break; }
        if (!matches)
            throw new DesktopError("POINT_OBSCURED", "Another accessibility control covers the ref's input point. Observe again or interact with covering_control / blocking_surface.", mintBlockerRefs ? DescribeControlBlocker(entry.Window, rawHit, point) : null);
        return point;
    }

    private void CheckPoint(WindowEntry window, Native.Point point, bool foreground = true)
    {
        if (foreground) EnsureForeground(window);
        var hit = Native.GetAncestor(Native.WindowFromPoint(point), 2);
        if (hit != window.Handle)
        {
            Native.GetWindowThreadProcessId(hit, out var pid);
            var type = new StringBuilder(256);
            Native.GetClassName(hit, type, type.Capacity);
            var modalHwnd = FindActiveModalOrOwnedPopup(window);
            throw new DesktopError("POINT_OBSCURED", "The input point is covered by a different window.", new
            {
                x = point.X,
                y = point.Y,
                covering_app = ProcessName((int)pid),
                covering_class = type.ToString(),
                covering_window = SummarizePopupWindow(hit, window, includeControls: hit == modalHwnd || (int)pid == window.Pid),
                modal_dialog = modalHwnd != IntPtr.Zero && modalHwnd != hit ? SummarizePopupWindow(modalHwnd, window, includeControls: true) : null,
                delivery = "not_sent"
            });
        }
    }

    private bool TryPhysicalClickOnElement(JsonElement args, ElementEntry target)
    {
        try
        {
            var bounds = target.Element.Current.BoundingRectangle;
            if (bounds.IsEmpty || bounds.Width < 2 || bounds.Height < 2) return false;
            var pt = new Native.Point((int)(bounds.X + bounds.Width / 2), (int)(bounds.Y + bounds.Height / 2));
            if (!Native.ForegroundOwns(target.Window.Handle)) return false;
            if (Native.GetAncestor(Native.WindowFromPoint(pt), 2) != target.Window.Handle) return false;
            var hit = AutomationElement.FromPoint(new System.Windows.Point(pt.X, pt.Y));
            var matches = false;
            for (var depth = 0; hit != null && depth < 40; depth++, hit = TreeWalker.ControlViewWalker.GetParent(hit))
            {
                if (RuntimeId(hit) == target.RuntimeId) { matches = true; break; }
            }
            if (!matches) return false;
            var button = args.Text("button") ?? "left";
            var count = args.Number("count", 1, 1, 3);
            Native.WithPointerModifiers(args, () => Native.ClickAt(pt.X, pt.Y, button, count));
            return true;
        }
        catch { return false; }
    }

    private void PhysicalElementAction(JsonElement args, ElementEntry target, string action)
    {
        var from = ElementPoint(target);
        if (action == "hover")
        {
            Native.PositionPointer(from.X, from.Y);
            return;
        }
        if (action == "drag")
        {
            var destination = DragDestinationWindow(args, target.Window);
            var to = DragDestinationPoint(args, target.Window, destination);
            SendDrag(args, target.Window, destination, from, to);
            return;
        }
        Native.WithPointerModifiers(args, () => Native.ClickAt(from.X, from.Y, action == "right_click" ? "right" : "left", action == "double_click" ? 2 : action == "triple_click" ? 3 : 1));
    }

    private WindowEntry DragDestinationWindow(JsonElement args, WindowEntry source) => args.Text("to_ref") is string reference ? Resolve(reference).Window : args.Text("to_window_id") is string id ? GetWindow(id) : source;

    private Native.Point DragDestinationPoint(JsonElement args, WindowEntry source, WindowEntry destination)
    {
        Native.RequireInputPrivilege(destination.Pid);
        if (args.Text("to_ref") is string reference)
        {
            var entry = Resolve(reference);
            if (!entry.Element.Current.IsEnabled || entry.Element.Current.IsPassword || entry.Element.Current.IsOffscreen) throw new DesktopError("NOT_ACTIONABLE", "Drag destination must be enabled, in view and non-password.");
            Native.RequireInputPrivilege(entry.ElementPid);
            return ElementPoint(entry, false);
        }
        return MapCapturePoint(args.Text("to_capture_id") ?? args.Text("capture_id"), destination, args.Number("to_x", -1, 0, 1599), args.Number("to_y", -1, 0, 1599), false);
    }

    private void SendDrag(JsonElement args, WindowEntry source, WindowEntry destination, Native.Point from, Native.Point to)
    {
        if (!Native.GetWindowRect(source.Handle, out var sourceRect) || !Native.GetWindowRect(destination.Handle, out var destinationRect)) throw new DesktopError("WINDOW_CHANGED", "Drag endpoint geometry is unavailable.");
        // Both endpoints pass identity/geometry/hit checks before either capture is consumed.
        foreach (var id in new[] { args.Text("capture_id"), args.Text("to_capture_id") }.OfType<string>().Distinct()) ConsumeCapture(id);
        Native.WithPointerModifiers(args, () => Native.DragBetween(from, to, args.Number("duration_ms", 350, 80, 2000), () => DragContext(source, destination, sourceRect, destinationRect), args.Number("drop_delay_ms", 500, 0, 2000)));
        ControlPresentation.FlashHighlight(new System.Drawing.Rectangle(to.X - 16, to.Y - 16, 32, 32));
    }

    private static bool DragContext(WindowEntry source, WindowEntry destination, Native.Rect sourceRect, Native.Rect destinationRect)
    {
        if (!Native.IsWindow(source.Handle) || !Native.IsWindow(destination.Handle) || !Native.GetWindowRect(source.Handle, out var currentSource) || !Native.GetWindowRect(destination.Handle, out var currentDestination) || !SameRect(sourceRect, currentSource) || !SameRect(destinationRect, currentDestination)) return false;
        Native.GetWindowThreadProcessId(source.Handle, out var sourcePid); Native.GetWindowThreadProcessId(destination.Handle, out var destinationPid);
        if (sourcePid != source.Pid || destinationPid != destination.Pid) return false;
        try { if (ProcessStarted(source.Pid) != source.Started || ProcessStarted(destination.Pid) != destination.Started) return false; }
        catch (DesktopError) { return false; }
        var foreground = Native.GetForegroundWindow();
        for (var depth = 0; foreground != IntPtr.Zero && depth < 20; depth++, foreground = Native.GetOwnedWindow(foreground, 4)) if (foreground == source.Handle || foreground == destination.Handle) return true;
        return Native.ForegroundOwns(source.Handle) || Native.ForegroundOwns(destination.Handle);
    }

    private void PointAction(JsonElement args, WindowEntry window, string action)
    {
        // Validate all action-specific arguments before consuming the capture or sending input.
        var button = args.Text("button") ?? "left";
        var count = args.Number("count", 1, 1, 3);
        var vertical = args.Number("vertical", 0, -2400, 2400);
        var horizontal = args.Number("horizontal", 0, -2400, 2400);
        if (button is not ("left" or "right" or "middle")) throw new DesktopError("INVALID_ARGUMENT", "Invalid mouse button.");
        if (action == "drag_point")
        {
            var destination = DragDestinationWindow(args, window);
            var to = DragDestinationPoint(args, window, destination);
            var from = MapCapturePoint(args.Text("capture_id"), window, args.Number("x", -1, 0, 1599), args.Number("y", -1, 0, 1599), true);
            ApproachPoint(from, false, PresentationTheme.ActionCaption("đang kéo thả"));
            CheckPoint(window, from, true);
            SendDrag(args, window, destination, from, to);
            return;
        }
        var point = action == "mouse_move"
            ? MapCapturePoint(args.Text("capture_id"), window, args.Number("x", -1, 0, 1599), args.Number("y", -1, 0, 1599), true)
            : CapturePoint(args, window);

        var wheelCue = PointerCue.None;
        var verb = ActionVerb(action);
        if (action == "mouse_wheel")
        {
            if (Math.Abs(vertical) >= Math.Abs(horizontal))
            {
                wheelCue = vertical > 0 ? PointerCue.ScrollUp : PointerCue.ScrollDown;
                verb = vertical > 0 ? "đang cuộn lên" : "đang cuộn xuống";
            }
            else
            {
                wheelCue = horizontal < 0 ? PointerCue.ScrollLeft : PointerCue.ScrollRight;
                verb = horizontal < 0 ? "đang cuộn trái" : "đang cuộn phải";
            }
        }
        ApproachPoint(point, action == "click_point", PresentationTheme.ActionCaption(verb), wheelCue);
        CheckPoint(window, point, true);
        Native.WithPointerModifiers(args, () =>
        {
            switch (action)
            {
                case "click_point": Native.ClickAt(point.X, point.Y, button, count); break;
                case "mouse_move": Native.PositionPointer(point.X, point.Y, immediate: true); break;
                case "mouse_wheel": Native.WheelAt(point.X, point.Y, vertical, horizontal); break;
            }
        });
    }

    private static void ApproachPoint(Native.Point point, bool pulseOnArrive, string caption, PointerCue cue = PointerCue.None)
    {
        var spot = new System.Windows.Rect(point.X - 14, point.Y - 14, 28, 28);
        CursorOverlay.Highlight(spot, false, pulseOnArrive, true, caption, waitGlide: true, cue: cue);
        _ = CursorOverlay.WaitBeforeAction();
    }
}
