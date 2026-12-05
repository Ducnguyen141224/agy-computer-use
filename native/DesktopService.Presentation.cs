using System.Diagnostics;
using System.Drawing;
using System.Runtime.InteropServices;
using System.Text;
using System.Text.Json;

namespace AgyComputerUse;

internal sealed partial class DesktopService
{
    // Internal bridge protocol: visible lifetime covers browser input, never model/tool idle time.
    private readonly Dictionary<string, IDisposable> presentationLeases = new();
    private static IntPtr cachedBrowserHwnd;
    private static IntPtr cachedRenderChildHwnd;
    private static long cachedBrowserTick;

    private object PresentationLease(JsonElement args)
    {
        if (args.ValueKind != JsonValueKind.Object) throw new DesktopError("INVALID_ARGUMENT", "Invalid presentation request.");
        var op = args.Text("operation");
        if (op == "begin")
        {
            EnsureDesktop(); ControlPresentation.Check();
            if (presentationLeases.Count >= 8) throw new DesktopError("INPUT_BUSY", "Too many active presentation leases.");
            var token = Guid.NewGuid().ToString("N");
            presentationLeases[token] = ControlPresentation.Begin(args.Text("label", 160), virtualCursor: true);
            return new { token };
        }
        if (op == "end")
        {
            var key = args.Text("token") ?? "";
            if (!presentationLeases.Remove(key, out var activity)) throw new DesktopError("INVALID_ARGUMENT", "Unknown presentation lease.");
            activity.Dispose(); return new { released = true };
        }
        if (op == "tab_visibility")
        {
            var tabId = args.Text("tab_id", 160);
            var isVisible = args.Flag("visible", true);
            ControlPresentation.SetBrowserTabVisibility(tabId, isVisible);
            return new { ok = true, tab_visible = isVisible };
        }
        if (op == "promote_window")
        {
            if (!Native.InteractiveDesktop()) return new { promoted = false };
            var hwnd = FindBrowserWindow(args);
            if (hwnd == IntPtr.Zero || Native.IsIconic(hwnd) || Native.IsCloaked(hwnd)) return new { promoted = false };
            const uint noMoveSizeActivate = 0x0001 | 0x0002 | 0x0010;
            _ = Native.SetWindowPos(hwnd, new IntPtr(-1), 0, 0, 0, 0, noMoveSizeActivate);
            _ = Native.SetWindowPos(hwnd, new IntPtr(-2), 0, 0, 0, 0, noMoveSizeActivate);
            return new { promoted = true };
        }
        if (op == "cue")
        {
            if (!Native.InteractiveDesktop() || !ControlPresentation.Active) return new { cued = false };
            ControlPresentation.Check();
            var tabId = args.Text("tab_id", 160);
            var tabVisible = args.Flag("tab_visible", true);
            if (!tabVisible)
            {
                ControlPresentation.SetBrowserTabVisibility(tabId, false);
                return new { cued = false, tab_hidden = true };
            }
            var label = args.Text("label", 160);
            if (label != null) ControlPresentation.SetActionCaption(label);
            var browserHwnd = FindBrowserWindow(args);
            if (browserHwnd == IntPtr.Zero || Native.IsIconic(browserHwnd) || Native.IsCloaked(browserHwnd))
            {
                ControlPresentation.SetBrowserTabVisibility(tabId, false);
                return new { cued = false };
            }
            if (!TryGetRenderRect(browserHwnd, args, out var renderRect)) return new { cued = false };
            var cueTitle = args.Text("title", 280);
            ControlPresentation.BindBrowserViewport(browserHwnd, renderRect, tabId, true, cueTitle);

            var vpW = Math.Max(1.0, args.Number("viewport_width", renderRect.Width, 1, 16384));
            var vpH = Math.Max(1.0, args.Number("viewport_height", renderRect.Height, 1, 16384));
            var emulated = args.Flag("emulated_viewport");
            double scaleX, scaleY;
            if (emulated)
            {
                var dpiScale = PresentationTheme.MonitorScale(renderRect);
                var fit = Math.Min(dpiScale, Math.Min(renderRect.Width / vpW, renderRect.Height / vpH));
                scaleX = scaleY = Math.Max(0.25, fit);
            }
            else
            {
                scaleX = renderRect.Width / vpW;
                scaleY = renderRect.Height / vpH;
            }

            Rectangle? screenBox = null;
            if (args.TryGetProperty("box_width", out _) && args.TryGetProperty("box_height", out _))
            {
                var bx = args.Number("box_x", 0, -16384, 32768);
                var by = args.Number("box_y", 0, -16384, 32768);
                var bw = args.Number("box_width", 0, 0, 16384);
                var bh = args.Number("box_height", 0, 0, 16384);
                if (bw > 0 && bh > 0)
                {
                    var mapped = new Rectangle(
                        renderRect.Left + (int)Math.Round(bx * scaleX),
                        renderRect.Top + (int)Math.Round(by * scaleY),
                        Math.Max(4, (int)Math.Round(bw * scaleX)),
                        Math.Max(4, (int)Math.Round(bh * scaleY)));
                    var clipped = Rectangle.Intersect(mapped, renderRect);
                    if (clipped.Width > 2 && clipped.Height > 2) screenBox = clipped;
                }
            }

            Point? screenPt = null;
            if (args.TryGetProperty("x", out _) && args.TryGetProperty("y", out _))
            {
                var cx = renderRect.Left + (int)Math.Round(args.Number("x", 0, -16384, 32768) * scaleX);
                var cy = renderRect.Top + (int)Math.Round(args.Number("y", 0, -16384, 32768) * scaleY);
                screenPt = new Point(
                    Math.Clamp(cx, renderRect.Left + 1, Math.Max(renderRect.Left + 1, renderRect.Right - 2)),
                    Math.Clamp(cy, renderRect.Top + 1, Math.Max(renderRect.Top + 1, renderRect.Bottom - 2)));
            }
            else if (screenBox is Rectangle sb)
            {
                screenPt = new Point(sb.Left + sb.Width / 2, sb.Top + sb.Height / 2);
            }

            if (screenPt is Point pt)
            {
                var hitTop = Native.GetAncestor(Native.WindowFromPoint(new Native.Point(pt.X, pt.Y)), 2);
                if (hitTop != browserHwnd && args.Flag("promote_window"))
                {
                    const uint noMoveSizeActivate = 0x0001 | 0x0002 | 0x0010;
                    _ = Native.SetWindowPos(browserHwnd, new IntPtr(-1), 0, 0, 0, 0, noMoveSizeActivate);
                    _ = Native.SetWindowPos(browserHwnd, new IntPtr(-2), 0, 0, 0, 0, noMoveSizeActivate);
                    hitTop = Native.GetAncestor(Native.WindowFromPoint(new Native.Point(pt.X, pt.Y)), 2);
                }
                if (hitTop != browserHwnd)
                {
                    ControlPresentation.SetBrowserTabVisibility(tabId, false);
                    return new { cued = false, obscured = true };
                }
                var pulse = args.Flag("pulse");
                var immediate = args.Flag("immediate");
                var waitGlide = args.Flag("wait_glide", true);
                var cue = ParseCueName(args.Text("cue", 32));
                ControlPresentation.Approach(screenBox, pt, pulse, label, immediate, waitGlide, cue, virtualCursor: true);
                return new { cued = true };
            }
            return new { cued = false };
        }
        throw new DesktopError("INVALID_ARGUMENT", "Invalid presentation operation.");
    }

    private static PointerCue ParseCueName(string? name) => name switch
    {
        "click" => PointerCue.Click,
        "scroll_up" => PointerCue.ScrollUp,
        "scroll_down" => PointerCue.ScrollDown,
        "scroll_left" => PointerCue.ScrollLeft,
        "scroll_right" => PointerCue.ScrollRight,
        "type" or "key" => PointerCue.TypeKey,
        _ => PointerCue.None
    };

    private static IntPtr FindBrowserWindow(JsonElement args)
    {
        var targetPid = args.Number("pid", 0, 0, int.MaxValue);
        var titleHint = args.Text("title", 300);
        var hasWinBounds = args.TryGetProperty("window_width", out _) && args.TryGetProperty("window_height", out _);
        var wx = hasWinBounds ? args.Number("window_x", 0, -32768, 32767) : 0;
        var wy = hasWinBounds ? args.Number("window_y", 0, -32768, 32767) : 0;
        var ww = hasWinBounds ? args.Number("window_width", 0, 0, 32768) : 0;
        var wh = hasWinBounds ? args.Number("window_height", 0, 0, 32768) : 0;

        var nowTick = Environment.TickCount64;
        if (cachedBrowserHwnd != IntPtr.Zero && nowTick - cachedBrowserTick < 400
            && Native.IsWindow(cachedBrowserHwnd) && Native.IsWindowVisible(cachedBrowserHwnd)
            && !Native.IsIconic(cachedBrowserHwnd) && !Native.IsCloaked(cachedBrowserHwnd)
            && Native.GetWindowRect(cachedBrowserHwnd, out var cRect) && cRect.Width >= 120 && cRect.Height >= 120)
        {
            if (targetPid > 0)
            {
                Native.GetWindowThreadProcessId(cachedBrowserHwnd, out var cPid);
                if (cPid == targetPid) return cachedBrowserHwnd;
            }
            else if (hasWinBounds && ww > 0 && wh > 0)
            {
                var scale = PresentationTheme.MonitorScale(new Rectangle(cRect.Left, cRect.Top, cRect.Width, cRect.Height));
                var dist = Math.Abs(cRect.Left - wx) + Math.Abs(cRect.Top - wy) + Math.Abs(cRect.Width - ww) + Math.Abs(cRect.Height - wh);
                var sDist = Math.Abs(cRect.Left - (int)Math.Round(wx * scale)) + Math.Abs(cRect.Top - (int)Math.Round(wy * scale))
                    + Math.Abs(cRect.Width - (int)Math.Round(ww * scale)) + Math.Abs(cRect.Height - (int)Math.Round(wh * scale));
                if (Math.Min(dist, sDist) < 80) return cachedBrowserHwnd;
            }
            else
            {
                return cachedBrowserHwnd;
            }
        }

        IntPtr best = IntPtr.Zero;
        var bestScore = int.MinValue;
        var foreground = Native.GetForegroundWindow();

        Native.EnumerateAllWindows((hwnd, _) =>
        {
            if (ControlPresentation.OwnsWindow(hwnd) || !Native.IsWindowVisible(hwnd) || Native.IsIconic(hwnd) || Native.IsCloaked(hwnd)) return true;
            var cls = new StringBuilder(128);
            Native.GetClassName(hwnd, cls, cls.Capacity);
            if (cls.ToString() != "Chrome_WidgetWin_1") return true;
            if (!Native.GetWindowRect(hwnd, out var rect) || rect.Width < 120 || rect.Height < 120) return true;

            Native.GetWindowThreadProcessId(hwnd, out var pid);
            if (targetPid > 0 && pid != targetPid) return true;

            var score = 0;
            if (targetPid > 0 && pid == targetPid) score += 1000;
            if (hwnd == foreground) score += 250;

            if (!string.IsNullOrWhiteSpace(titleHint))
            {
                var tb = new StringBuilder(512);
                Native.GetWindowText(hwnd, tb, tb.Capacity);
                if (tb.ToString().Contains(titleHint, StringComparison.OrdinalIgnoreCase)) score += 400;
            }

            if (hasWinBounds && ww > 0 && wh > 0)
            {
                var scale = PresentationTheme.MonitorScale(new Rectangle(rect.Left, rect.Top, rect.Width, rect.Height));
                var dist = Math.Abs(rect.Left - wx) + Math.Abs(rect.Top - wy) + Math.Abs(rect.Width - ww) + Math.Abs(rect.Height - wh);
                var scaledDist = Math.Abs(rect.Left - (int)Math.Round(wx * scale)) + Math.Abs(rect.Top - (int)Math.Round(wy * scale))
                    + Math.Abs(rect.Width - (int)Math.Round(ww * scale)) + Math.Abs(rect.Height - (int)Math.Round(wh * scale));
                var err = Math.Min(dist, scaledDist);
                if (err < 80) score += 600 - err * 4;
                else if (err < 240) score += 200 - err / 2;
            }

            if (score > bestScore)
            {
                bestScore = score;
                best = hwnd;
            }
            return true;
        }, IntPtr.Zero);

        if (best != IntPtr.Zero)
        {
            if (best != cachedBrowserHwnd) cachedRenderChildHwnd = IntPtr.Zero;
            cachedBrowserHwnd = best;
            cachedBrowserTick = nowTick;
        }
        return best;
    }

    internal static bool TryGetQuickRenderRect(IntPtr browserHwnd, out Rectangle renderRect)
    {
        if (browserHwnd == cachedBrowserHwnd && cachedRenderChildHwnd != IntPtr.Zero
            && Native.IsWindow(cachedRenderChildHwnd) && Native.IsWindowVisible(cachedRenderChildHwnd)
            && Native.GetWindowRect(cachedRenderChildHwnd, out var cr) && cr.Width > 40 && cr.Height > 40)
        {
            renderRect = new Rectangle(cr.Left, cr.Top, cr.Width, cr.Height);
            return true;
        }
        return TryGetRenderRectCore(browserHwnd, out renderRect);
    }

    private static bool TryGetRenderRect(IntPtr browserHwnd, JsonElement args, out Rectangle renderRect) =>
        TryGetQuickRenderRect(browserHwnd, out renderRect);

    private static bool TryGetRenderRectCore(IntPtr browserHwnd, out Rectangle renderRect)
    {
        Rectangle bestChild = Rectangle.Empty;
        IntPtr bestChildHwnd = IntPtr.Zero;
        var bestArea = 0;
        EnumChildWindows(browserHwnd, (child, _) =>
        {
            if (!Native.IsWindowVisible(child)) return true;
            var cls = new StringBuilder(128);
            Native.GetClassName(child, cls, cls.Capacity);
            if (cls.ToString() != "Chrome_RenderWidgetHostHWND") return true;
            if (!Native.GetWindowRect(child, out var r) || r.Width <= 40 || r.Height <= 40) return true;
            var area = r.Width * r.Height;
            if (area > bestArea)
            {
                bestArea = area;
                bestChildHwnd = child;
                bestChild = new Rectangle(r.Left, r.Top, r.Width, r.Height);
            }
            return true;
        }, IntPtr.Zero);

        if (bestArea > 0)
        {
            if (browserHwnd == cachedBrowserHwnd) cachedRenderChildHwnd = bestChildHwnd;
            renderRect = bestChild;
            return true;
        }

        if (!Native.GetWindowRect(browserHwnd, out var win) || win.Width <= 40 || win.Height <= 40)
        {
            renderRect = Rectangle.Empty;
            return false;
        }
        var scale = PresentationTheme.MonitorScale(new Rectangle(win.Left, win.Top, win.Width, win.Height));
        var border = (int)Math.Round(8 * scale);
        var topChrome = (int)Math.Round(88 * scale);
        renderRect = new Rectangle(
            win.Left + border,
            win.Top + topChrome,
            Math.Max(40, win.Width - border * 2),
            Math.Max(40, win.Height - topChrome - border));
        return true;
    }

    private delegate bool ChildEnumProc(IntPtr hwnd, IntPtr lParam);
    [DllImport("user32.dll")] private static extern bool EnumChildWindows(IntPtr hWndParent, ChildEnumProc lpEnumFunc, IntPtr lParam);
}
