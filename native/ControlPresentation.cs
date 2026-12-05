using System.Drawing;
using System.Drawing.Drawing2D;
using System.Runtime.InteropServices;
using System.Windows.Forms;

namespace AgyComputerUse;

// Click-through activity indicator. Escape latches a stop; it never undoes delivered input.
internal static class ControlPresentation
{
    private static readonly EventWaitHandle Stopped = new(false, EventResetMode.ManualReset,
        "Local\\AgyComputerUse.Stopped." + System.Security.Principal.WindowsIdentity.GetCurrent().User!.Value + ControlScope.Suffix);
    private static readonly HookCallback Callback = Keyboard;
    private static readonly HookCallback MouseCallback = Mouse;
    private static readonly object hookGate = new();
    private static Thread? hookThread;
    private static uint hookThreadId;
    private static IntPtr hook;
    private static IntPtr mouseHook;
    private static string? lastStopReason;
    private static ActivityForm? form;
    private static BannerPresenter? banner;
    private static PointerPresenter? pointer;
    private static HighlightPresenter? highlight;
    private static string? pinnedBannerLabel;
    private static string? transientBannerLabel;
    private static Rectangle? activeBannerMonitor;
    private static long activeBannerTick;
    private static readonly object pointGate = new();
    private static Point latestPoint;
    private static bool latestPulse;
    private static bool latestImmediate;
    private static int pointQueued;
    private static int owners;
    private static int taskActive;
    private static int flowLatched;
    private static int suppressScreenChrome;
    private static IntPtr browserAnchorHwnd;
    private static Rectangle browserViewportRect;
    private static string? browserPresentedTabId;
    private static string? browserPresentedTitle;
    private static volatile bool browserTabVisible = true;
    private static long lastBrowserCueTick;
    private static long lastBrowserRectCheckTick;
    private static long lastArmedTick;
    private static int stopNotified;
    private static long until;
    private static volatile bool visible;
    internal static IntPtr WindowHandle;
    internal static IntPtr BannerWindowHandle;
    internal static IntPtr PointerWindowHandle;
    internal static IntPtr HighlightWindowHandle;

    internal static bool OwnsWindow(IntPtr window) =>
        window != IntPtr.Zero && (window == WindowHandle || window == BannerWindowHandle || window == PointerWindowHandle || window == HighlightWindowHandle);

    internal static bool Paused => Stopped.WaitOne(0);
    private const int IdleHideMs = 120;
    private const int FadeOutMs = 110;
    private const long FlowHoldMs = 25000;
    private const long ArmedAutoExpireMs = 60000;

    private static bool FlowSustained =>
        Volatile.Read(ref taskActive) != 0
        && Volatile.Read(ref flowLatched) != 0
        && Environment.TickCount64 - Interlocked.Read(ref lastArmedTick) < FlowHoldMs;

    internal static bool Active =>
        !Paused && (Volatile.Read(ref owners) > 0 || FlowSustained || Environment.TickCount64 < Interlocked.Read(ref until));
    internal static bool Armed =>
        !Paused && (Active || (Volatile.Read(ref taskActive) != 0 && Environment.TickCount64 - Interlocked.Read(ref lastArmedTick) < ArmedAutoExpireMs));

    internal static object StartTask()
    {
        Check();
        EnsureHookThread();
        Interlocked.Exchange(ref lastArmedTick, Environment.TickCount64);
        Interlocked.Exchange(ref taskActive, 1);
        return Status();
    }

    internal static void TouchArmed()
    {
        if (Volatile.Read(ref taskActive) != 0) Interlocked.Exchange(ref lastArmedTick, Environment.TickCount64);
    }

    private static void EnsureHookThread()
    {
        Check();
        lock (hookGate)
        {
            if (hook != IntPtr.Zero && hookThread?.IsAlive == true) return;
            using var ready = new ManualResetEventSlim(false);
            Exception? failure = null;
            hookThread = new Thread(() =>
            {
                hookThreadId = GetCurrentThreadId();
                // Force creation of the thread message queue before installing WH_KEYBOARD_LL.
                _ = PeekMessage(out _, IntPtr.Zero, 0, 0, 0);
                hook = SetWindowsHookEx(13, Callback, GetModuleHandle(null), 0);
                if (hook == IntPtr.Zero)
                {
                    failure = new DesktopError("STOP_HOOK_UNAVAILABLE", "Cannot register Escape stop. No new action was started.");
                    ready.Set();
                    return;
                }
                mouseHook = SetWindowsHookEx(14, MouseCallback, GetModuleHandle(null), 0);
                ready.Set();
                while (GetMessage(out var msg, IntPtr.Zero, 0, 0) > 0)
                {
                    if (msg.Message == 0x0012) break; // WM_QUIT
                    TranslateMessage(ref msg);
                    DispatchMessage(ref msg);
                }
                if (mouseHook != IntPtr.Zero) { UnhookWindowsHookEx(mouseHook); mouseHook = IntPtr.Zero; }
                if (hook != IntPtr.Zero) { UnhookWindowsHookEx(hook); hook = IntPtr.Zero; }
            }) { IsBackground = true, Priority = ThreadPriority.Highest, Name = "AGY Escape hook" };
            hookThread.Start();
            if (!ready.Wait(3000)) throw new DesktopError("STOP_HOOK_UNAVAILABLE", "Timed out initializing Escape stop hook.");
            if (failure != null) throw failure;
        }
    }

    private static void StopHookThread()
    {
        lock (hookGate)
        {
            if (hookThreadId != 0) PostThreadMessage(hookThreadId, 0x0012, IntPtr.Zero, IntPtr.Zero);
            hookThread?.Join(500);
            hookThread = null;
            hookThreadId = 0;
        }
    }

    internal static object EndTask()
    {
        Interlocked.Exchange(ref taskActive, 0);
        Interlocked.Exchange(ref flowLatched, 0);
        Interlocked.Exchange(ref suppressScreenChrome, 0);
        Interlocked.Exchange(ref until, 0);
        ClearBrowserBinding();
        transientBannerLabel = null;
        if (form != null)
        {
            PresentationDispatcher.Run(() =>
            {
                if (Volatile.Read(ref owners) == 0)
                {
                    form?.Rest(); banner?.Rest(); pointer?.Rest(); highlight?.Rest();
                    visible = false;
                    CursorOverlay.Suspend(true);
                }
                return true;
            });
        }
        return Status();
    }

    private static void ClearBrowserBinding()
    {
        browserAnchorHwnd = IntPtr.Zero;
        browserViewportRect = Rectangle.Empty;
        browserPresentedTabId = null;
        browserPresentedTitle = null;
        browserTabVisible = true;
        Interlocked.Exchange(ref lastBrowserCueTick, 0);
    }

    internal static void BindBrowserViewport(IntPtr hwnd, Rectangle renderRect, string? tabId, bool tabVisible, string? tabTitle = null)
    {
        browserAnchorHwnd = hwnd;
        browserViewportRect = renderRect;
        if (!string.IsNullOrWhiteSpace(tabId)) browserPresentedTabId = tabId;
        browserPresentedTitle = string.IsNullOrWhiteSpace(tabTitle) ? null : tabTitle.Trim();
        browserTabVisible = tabVisible;
        Interlocked.Exchange(ref lastBrowserCueTick, Environment.TickCount64);
        PresentationDispatcher.Post(() =>
        {
            if (!tabVisible)
            {
                pointer?.Rest();
                highlight?.Rest();
                return;
            }
            pointer?.SetViewportClip(renderRect);
            highlight?.SetViewportClip(renderRect);
        });
    }

    internal static void SetBrowserTabVisibility(string? tabId, bool isVisible)
    {
        if (!string.IsNullOrWhiteSpace(tabId) && browserPresentedTabId != null && !string.Equals(tabId, browserPresentedTabId, StringComparison.Ordinal))
            return;
        browserTabVisible = isVisible;
        if (!isVisible && form != null)
        {
            PresentationDispatcher.Post(() =>
            {
                pointer?.Rest();
                highlight?.Rest();
            });
        }
    }

    internal static bool CanRenderBrowserOverlay()
    {
        if (Paused || !Active) return false;
        if (!browserTabVisible) return false;
        var cueTick = Interlocked.Read(ref lastBrowserCueTick);
        if (Volatile.Read(ref owners) == 0 && cueTick > 0 && Environment.TickCount64 - cueTick > 1400)
            return false;
        var hwnd = browserAnchorHwnd;
        if (hwnd != IntPtr.Zero && (!Native.IsWindow(hwnd) || !Native.IsWindowVisible(hwnd) || Native.IsIconic(hwnd) || Native.IsCloaked(hwnd)))
            return false;
        return true;
    }

    internal static IDisposable Begin(string? caption = null, bool virtualCursor = false)
    {
        Check();
        EnsureHookThread();
        var nowTick = Environment.TickCount64;
        Interlocked.Exchange(ref lastArmedTick, nowTick);
        Interlocked.Exchange(ref suppressScreenChrome, virtualCursor ? 1 : 0);
        if (Volatile.Read(ref taskActive) != 0)
            Interlocked.Exchange(ref flowLatched, 1);
        PresentationDispatcher.Run(() =>
        {
            Check();
            form ??= new ActivityForm();
            banner ??= new BannerPresenter();
            pointer ??= new PointerPresenter();
            highlight ??= new HighlightPresenter();
            if (!string.IsNullOrWhiteSpace(caption)) transientBannerLabel = caption.Trim();
            Interlocked.Increment(ref owners);
            Interlocked.Exchange(ref until, 0);
            try
            {
                if (virtualCursor)
                {
                    form.HideChromeKeepClock();
                    banner.Rest();
                    visible = false;
                }
                else
                {
                    ClearBrowserBinding();
                    pointer.SetViewportClip(null);
                    highlight.SetViewportClip(null);
                    form.Wake();
                    var initialMonitor = ResolveInitialBannerMonitor();
                    banner.ShowBanner(CurrentBannerText(), 255, initialMonitor);
                    visible = true;
                }
                pointer.SetVirtualMode(virtualCursor);
                pointer.Wake(null, virtualCursor);
                RestackZOrder();
                WindowHandle = form.Handle;
                BannerWindowHandle = banner.Handle;
                PointerWindowHandle = pointer.Handle;
                HighlightWindowHandle = highlight.Handle;
            }
            catch
            {
                Interlocked.Decrement(ref owners);
                form.Rest(); banner.Rest(); pointer.Rest(); highlight.Rest();
                throw;
            }
            CursorOverlay.Suspend(false);
            return true;
        });
        return new Activity();
    }

    private static string? CurrentBannerText() => pinnedBannerLabel ?? transientBannerLabel;

    private static void RestackZOrder()
    {
        if (form?.Visible == true) Native.SetWindowPos(form.Handle, new IntPtr(-1), 0, 0, 0, 0, 0x13);
        if (banner?.Visible == true) Native.SetWindowPos(banner.Handle, new IntPtr(-1), 0, 0, 0, 0, 0x13);
        if (highlight?.Visible == true) Native.SetWindowPos(highlight.Handle, new IntPtr(-1), 0, 0, 0, 0, 0x13);
        pointer?.PromoteTopMost();
    }

    private sealed class Activity : IDisposable
    {
        private bool disposed;
        public void Dispose()
        {
            if (disposed) return;
            disposed = true;
            Interlocked.Exchange(ref lastArmedTick, Environment.TickCount64);
            if (Interlocked.Decrement(ref owners) == 0 && !Paused && !FlowSustained)
                Interlocked.Exchange(ref until, Environment.TickCount64 + IdleHideMs);
        }
    }

    internal static void Check()
    {
        if (Paused)
        {
            var reason = Volatile.Read(ref lastStopReason) ?? "escape";
            var msg = reason == "physical_mouse_takeover"
                ? "Control was stopped because physical user mouse input took over. Inspect the UI; resume only after a new explicit user instruction."
                : "Control was stopped with Escape. Inspect the UI; resume only after a new explicit user instruction.";
            throw new DesktopError("USER_STOPPED", msg, new { delivery = "unknown", stop_reason = reason, resume = "desktop_system control_resume" });
        }
    }

    internal static void Delay(int milliseconds) { if (Stopped.WaitOne(Math.Max(0, milliseconds))) Check(); }

    internal static object Status() => new
    {
        paused = Paused,
        stop_reason = Paused ? (Volatile.Read(ref lastStopReason) ?? "escape") : null,
        active = Active,
        armed = Armed,
        flow_latched = FlowSustained,
        task_active = Volatile.Read(ref taskActive) != 0 && !Paused,
        rendered = visible && WindowHandle != IntPtr.Zero,
        screen_border_suppressed = Volatile.Read(ref suppressScreenChrome) != 0,
        pointer_visible = pointer != null && PresentationDispatcher.Run(() => pointer?.Visible == true),
        border = PresentationTheme.EdgeHex,
        escape_to_stop = true,
        physical_mouse_takeover = mouseHook != IntPtr.Zero,
        idle_hide_ms = IdleHideMs,
        flow_hold_ms = FlowHoldMs,
        visibility_policy = "continuous across active flow until control_end or Escape; pure read-only tasks stay hidden",
        scope = "current interactive user; RAM only",
        resume_requires = "new explicit user instruction",
        presentation = form == null ? null : PresentationDispatcher.Run<object>(() => new { border_paints = form.Paints, pointer = pointer?.Metrics() })
    };

    internal static object Resume() { Volatile.Write(ref lastStopReason, null); Interlocked.Exchange(ref stopNotified, 0); Stopped.Reset(); return Status(); }
    internal static void PreserveStop() { Volatile.Write(ref lastStopReason, "escape"); Stopped.Set(); }

    internal static void Stop(string reason = "escape")
    {
        if (Interlocked.CompareExchange(ref lastStopReason, reason, null) != null && !Paused)
            Volatile.Write(ref lastStopReason, reason);
        Interlocked.Exchange(ref taskActive, 0);
        Interlocked.Exchange(ref flowLatched, 0);
        Interlocked.Exchange(ref suppressScreenChrome, 0);
        Interlocked.Exchange(ref until, 0);
        Stopped.Set();
        var first = Interlocked.Exchange(ref stopNotified, 1) == 0;
        PresentationDispatcher.Post(() =>
        {
            if (!Paused && Active) return;
            form?.Rest(); banner?.Rest(); pointer?.Rest(); highlight?.Rest();
            visible = false;
            CursorOverlay.Suspend(true);
        });
        // The bridge may terminate a blocked helper: release our own input before notifying it.
        ThreadPool.QueueUserWorkItem(_ => { Native.ReleaseOwnedInput(); if (first) Program.ControlStopped(); });
    }

    private static Rectangle ResolveInitialBannerMonitor()
    {
        if (activeBannerMonitor is Rectangle recent && Environment.TickCount64 - activeBannerTick < 8000)
            return recent;
        var fg = Native.GetForegroundWindow();
        if (fg != IntPtr.Zero && !OwnsWindow(fg) && Native.GetWindowRect(fg, out var wr) && wr.Width > 0 && wr.Height > 0)
        {
            var m = PresentationTheme.GetDisplayMetrics(new Rectangle(wr.Left, wr.Top, wr.Width, wr.Height)).Bounds;
            activeBannerMonitor = m;
            activeBannerTick = Environment.TickCount64;
            return m;
        }
        if (Native.GetPhysicalCursorPos(out var cur))
        {
            var m = PresentationTheme.GetDisplayMetrics(new Point(cur.X, cur.Y)).Bounds;
            activeBannerMonitor = m;
            activeBannerTick = Environment.TickCount64;
            return m;
        }
        return Screen.PrimaryScreen?.Bounds ?? new Rectangle(0, 0, 1920, 1080);
    }

    internal static void FocusMonitor(Point pt)
    {
        var mon = PresentationTheme.GetDisplayMetrics(pt).Bounds;
        activeBannerTick = Environment.TickCount64;
        if (activeBannerMonitor == mon) return;
        activeBannerMonitor = mon;
        if (banner != null && Volatile.Read(ref suppressScreenChrome) == 0)
            PresentationDispatcher.Post(() => { if (Active && Volatile.Read(ref suppressScreenChrome) == 0 && banner?.Visible == true) banner.ShowBanner(CurrentBannerText(), 255, activeBannerMonitor); });
    }

    internal static void FocusMonitor(Rectangle rect)
    {
        if (rect.Width <= 0 || rect.Height <= 0) return;
        FocusMonitor(new Point(rect.Left + rect.Width / 2, rect.Top + rect.Height / 2));
    }

    internal static void SetBanner(string? text)
    {
        var normalized = string.IsNullOrWhiteSpace(text) ? null : text.Trim();
        if (pinnedBannerLabel == normalized) return;
        pinnedBannerLabel = normalized;
        if (banner != null && Volatile.Read(ref suppressScreenChrome) == 0)
            PresentationDispatcher.Post(() => { if (Active && Volatile.Read(ref suppressScreenChrome) == 0 && banner?.Visible == true) banner.ShowBanner(CurrentBannerText(), 255, activeBannerMonitor); });
    }

    internal static void SetActionCaption(string? text)
    {
        var normalized = string.IsNullOrWhiteSpace(text) ? null : text.Trim();
        if (transientBannerLabel == normalized) return;
        transientBannerLabel = normalized;
        if (banner != null && pinnedBannerLabel == null && Volatile.Read(ref suppressScreenChrome) == 0)
            PresentationDispatcher.Post(() => { if (Active && Volatile.Read(ref suppressScreenChrome) == 0 && banner?.Visible == true) banner.ShowBanner(CurrentBannerText(), 255, activeBannerMonitor); });
    }

    internal static bool Approach(Rectangle? bounds, Point? point, bool pulse, string? actionCaption = null, bool immediate = false, bool waitGlide = true, PointerCue cue = PointerCue.None, bool virtualCursor = false)
    {
        if (!Active) return false;
        if (actionCaption != null) SetActionCaption(actionCaption);
        var targetPoint = point ?? (bounds is Rectangle b && b.Width > 0 && b.Height > 0 ? new Point(b.Left + b.Width / 2, b.Top + b.Height / 2) : (Point?)null);
        if (targetPoint is Point focusPt) FocusMonitor(focusPt);
        else if (bounds is Rectangle focusRect) FocusMonitor(focusRect);

        var targetSize = bounds is Rectangle szRect && szRect.Width > 0 && szRect.Height > 0
            ? Math.Min(szRect.Width, szRect.Height)
            : 28f;
        var glideMs = 0;
        if (targetPoint is Point pt && !CursorOverlay.HasEnabledProfile)
        {
            glideMs = PresentationDispatcher.Run(() => Active && pointer != null ? pointer.MovePointer(pt, pulse, immediate, cue, targetSize, virtualCursor) : 0);
        }
        var waited = false;
        if (waitGlide && glideMs > 0)
        {
            var waitMs = virtualCursor ? Math.Min(glideMs, Math.Max(18, (int)Math.Ceiling(glideMs * 0.65))) : glideMs + 2;
            Delay(waitMs);
            waited = true;
        }
        if (bounds is Rectangle rect && rect.Width > 0 && rect.Height > 0 && !CursorOverlay.HasEnabledProfile)
        {
            PresentationDispatcher.Post(() =>
            {
                if (!Active || CursorOverlay.HasEnabledProfile) return;
                if (virtualCursor && !CanRenderBrowserOverlay()) return;
                highlight?.Flash(rect, virtualCursor);
                pointer?.PromoteTopMost();
            });
        }
        return waited;
    }

    internal static void TriggerCue(PointerCue cue)
    {
        if (!Active || CursorOverlay.HasEnabledProfile || cue == PointerCue.None) return;
        PresentationDispatcher.Post(() => { if (Active && !CursorOverlay.HasEnabledProfile) pointer?.TriggerCue(cue); });
    }

    internal static void FlashHighlight(Rectangle bounds)
    {
        if (!Active || CursorOverlay.HasEnabledProfile || bounds.Width <= 0 || bounds.Height <= 0) return;
        FocusMonitor(bounds);
        PresentationDispatcher.Post(() =>
        {
            if (!Active || CursorOverlay.HasEnabledProfile) return;
            highlight?.Flash(bounds);
            pointer?.PromoteTopMost();
        });
    }

    internal static void Pointer(int x, int y, bool pulse = false, bool immediate = false)
    {
        if (!Active) return;
        FocusMonitor(new Point(x, y));
        lock (pointGate) { latestPoint = new(x, y); latestPulse |= pulse; latestImmediate |= immediate; }
        if (Interlocked.Exchange(ref pointQueued, 1) != 0) return;
        PresentationDispatcher.Post(() =>
        {
            Point point; bool clicked, snap;
            lock (pointGate) { point = latestPoint; clicked = latestPulse; snap = latestImmediate; latestPulse = false; latestImmediate = false; Interlocked.Exchange(ref pointQueued, 0); }
            if (Active) pointer?.MovePointer(point, clicked, snap);
        });
    }

    internal static void ProfilesChanged()
    {
        if (form == null) return;
        PresentationDispatcher.Post(() => { if (CursorOverlay.HasEnabledProfile) { pointer?.Rest(); highlight?.Rest(); } else if (Active) pointer?.Wake(); });
    }

    internal static void Close()
    {
        CursorOverlay.Suspend(true);
        Interlocked.Exchange(ref taskActive, 0);
        Interlocked.Exchange(ref flowLatched, 0);
        Interlocked.Exchange(ref suppressScreenChrome, 0);
        Interlocked.Exchange(ref until, 0);
        StopHookThread();
        if (form != null)
        {
            PresentationDispatcher.Run(() =>
            {
                highlight?.Close(); highlight = null; HighlightWindowHandle = IntPtr.Zero;
                pointer?.Close(); pointer = null; PointerWindowHandle = IntPtr.Zero;
                banner?.Close(); banner = null; BannerWindowHandle = IntPtr.Zero;
                form?.Close(); form = null; visible = false; WindowHandle = IntPtr.Zero;
                return true;
            });
        }
        PresentationDispatcher.Shutdown();
    }

    private static IntPtr Keyboard(int code, IntPtr message, IntPtr data)
    {
        if (code >= 0)
        {
            var key = Marshal.PtrToStructure<KeyData>(data);
            if (key.Key == 0x1B && key.ExtraInfo != Native.InputTag && (message == new IntPtr(0x100) || message == new IntPtr(0x104)) && Armed)
            {
                Stop("escape"); return new IntPtr(1);
            }
            if (key.ExtraInfo == Native.InputTag && Paused && (key.Flags & 0x80) == 0) return new IntPtr(1);
        }
        return CallNextHookEx(hook, code, message, data);
    }

    private static IntPtr Mouse(int code, IntPtr message, IntPtr data)
    {
        if (code >= 0)
        {
            var msg = (int)message;
            if ((msg == 0x0201 || msg == 0x0204 || msg == 0x0207)
                && Volatile.Read(ref owners) > 0
                && Volatile.Read(ref suppressScreenChrome) == 0
                && ControlScope.Suffix.Length == 0
                && !Paused)
            {
                var mouse = Marshal.PtrToStructure<MouseData>(data);
                if ((mouse.Flags & 0x03) == 0 && mouse.ExtraInfo != Native.InputTag)
                {
                    ThreadPool.QueueUserWorkItem(_ => Stop("physical_mouse_takeover"));
                }
            }
        }
        return CallNextHookEx(mouseHook, code, message, data);
    }

    private delegate IntPtr HookCallback(int code, IntPtr message, IntPtr data);
    [StructLayout(LayoutKind.Sequential)] private struct KeyData { internal uint Key, Scan, Flags, Time; internal UIntPtr ExtraInfo; }
    [StructLayout(LayoutKind.Sequential)] private struct MouseData { internal Native.Point Pt; internal uint MouseDataRaw, Flags, Time; internal UIntPtr ExtraInfo; }
    [StructLayout(LayoutKind.Sequential)] private struct Msg { internal IntPtr Hwnd; internal uint Message; internal IntPtr WParam, LParam; internal uint Time; internal Native.Point Pt; }
    [DllImport("user32.dll", SetLastError = true)] private static extern IntPtr SetWindowsHookEx(int id, HookCallback callback, IntPtr module, uint thread);
    [DllImport("user32.dll")] private static extern bool UnhookWindowsHookEx(IntPtr hook);
    [DllImport("user32.dll")] private static extern IntPtr CallNextHookEx(IntPtr hook, int code, IntPtr message, IntPtr data);
    [DllImport("user32.dll")] private static extern int GetMessage(out Msg lpMsg, IntPtr hWnd, uint wMsgFilterMin, uint wMsgFilterMax);
    [DllImport("user32.dll")] private static extern bool PeekMessage(out Msg lpMsg, IntPtr hWnd, uint wMsgFilterMin, uint wMsgFilterMax, uint wRemoveMsg);
    [DllImport("user32.dll")] private static extern bool TranslateMessage(ref Msg lpMsg);
    [DllImport("user32.dll")] private static extern IntPtr DispatchMessage(ref Msg lpMsg);
    [DllImport("user32.dll")] private static extern bool PostThreadMessage(uint idThread, uint msg, IntPtr wParam, IntPtr lParam);
    [DllImport("kernel32.dll")] private static extern uint GetCurrentThreadId();
    [DllImport("kernel32.dll", CharSet = CharSet.Unicode)] private static extern IntPtr GetModuleHandle(string? name);

    private sealed class ActivityForm : Form
    {
        private readonly System.Windows.Forms.Timer clock = new() { Interval = 16 };
        internal long Paints;
        private LayeredSurface? artwork;
        private Rectangle drawnBounds;
        private byte currentAlpha = 255;
        private long fadeStartedTick;

        internal ActivityForm()
        {
            Text = "AGY control indicator"; ShowInTaskbar = false; FormBorderStyle = FormBorderStyle.None;
            StartPosition = FormStartPosition.Manual; Bounds = SystemInformation.VirtualScreen;
            AutoScaleMode = AutoScaleMode.None; TopMost = true;
            clock.Tick += (_, _) =>
            {
                if (Paused)
                {
                    Rest(); banner?.Rest(); pointer?.Rest(); highlight?.Rest();
                    visible = false; CursorOverlay.Suspend(true);
                    return;
                }
                if (Active)
                {
                    fadeStartedTick = 0;
                    if (Volatile.Read(ref suppressScreenChrome) != 0)
                    {
                        if (Visible) Hide();
                        banner?.Rest();
                        visible = false;
                        if (!CanRenderBrowserOverlay())
                        {
                            pointer?.Rest();
                            highlight?.Rest();
                            return;
                        }
                        var checkNow = Environment.TickCount64;
                        if (browserAnchorHwnd != IntPtr.Zero && checkNow - Interlocked.Read(ref lastBrowserRectCheckTick) >= 32)
                        {
                            Interlocked.Exchange(ref lastBrowserRectCheckTick, checkNow);
                            if (browserPresentedTitle is { Length: > 0 } expectedTitle)
                            {
                                var winTitleBuf = new System.Text.StringBuilder(512);
                                Native.GetWindowText(browserAnchorHwnd, winTitleBuf, winTitleBuf.Capacity);
                                var winTitle = winTitleBuf.ToString();
                                if (winTitle.Length > 0 && !winTitle.Contains(expectedTitle, StringComparison.OrdinalIgnoreCase))
                                {
                                    pointer?.Rest();
                                    highlight?.Rest();
                                    return;
                                }
                            }
                            if (DesktopService.TryGetQuickRenderRect(browserAnchorHwnd, out var liveRect) && liveRect != browserViewportRect)
                            {
                                browserViewportRect = liveRect;
                                pointer?.SetViewportClip(liveRect);
                                highlight?.SetViewportClip(liveRect);
                            }
                            if (pointer?.Visible == true)
                            {
                                var tip = pointer.CurrentScreenTip;
                                if (!browserViewportRect.IsEmpty && !browserViewportRect.Contains(tip))
                                {
                                    pointer.Rest();
                                    highlight?.Rest();
                                    return;
                                }
                                var topHwnd = Native.GetAncestor(Native.WindowFromPoint(new Native.Point(tip.X, tip.Y)), 2);
                                if (topHwnd != IntPtr.Zero && topHwnd != browserAnchorHwnd && !OwnsWindow(topHwnd))
                                {
                                    pointer.Rest();
                                    highlight?.Rest();
                                    return;
                                }
                            }
                        }
                        return;
                    }
                    if (Bounds != SystemInformation.VirtualScreen) { Bounds = SystemInformation.VirtualScreen; DrawArtwork(255); }
                    else if (currentAlpha != 255) SetAlpha(255);
                    if (!Visible) { Wake(); visible = true; }
                    return;
                }
                var now = Environment.TickCount64;
                if (fadeStartedTick == 0) fadeStartedTick = now;
                var elapsed = now - fadeStartedTick;
                if (elapsed >= FadeOutMs)
                {
                    Rest(); banner?.Rest(); pointer?.Rest(); highlight?.Rest();
                    visible = false;
                    transientBannerLabel = null;
                    return;
                }
                var alpha = (byte)Math.Clamp((int)Math.Round(255d * (1d - elapsed / (double)FadeOutMs)), 1, 254);
                SetAlpha(alpha);
                banner?.SetAlpha(alpha);
                pointer?.SetAlpha(alpha);
            };
            clock.Start();
        }

        internal void Wake()
        {
            fadeStartedTick = 0;
            clock.Start();
            if (!Visible)
            {
                DrawArtwork(255);
                Show();
            }
            else if (Bounds != SystemInformation.VirtualScreen)
            {
                Bounds = SystemInformation.VirtualScreen;
                DrawArtwork(255);
            }
            else if (currentAlpha != 255)
            {
                SetAlpha(255);
            }
            Native.SetWindowPos(Handle, new IntPtr(-1), 0, 0, 0, 0, 0x13);
        }

        internal void HideChromeKeepClock()
        {
            fadeStartedTick = 0;
            clock.Start();
            if (Visible) Hide();
            currentAlpha = 255;
        }

        internal void Rest()
        {
            fadeStartedTick = 0;
            clock.Stop();
            if (Visible) Hide();
            currentAlpha = 255;
        }

        private void SetAlpha(byte alpha)
        {
            if (artwork == null || currentAlpha == alpha) return;
            currentAlpha = alpha;
            var bounds = SystemInformation.VirtualScreen;
            artwork.Present(Handle, bounds.Left, bounds.Top, alpha);
        }

        protected override bool ShowWithoutActivation => true;
        protected override CreateParams CreateParams { get { var p = base.CreateParams; p.ExStyle |= 0x080800A0; return p; } }
        protected override void WndProc(ref Message m) { if (m.Msg == 0x84) { m.Result = new IntPtr(-1); return; } if (m.Msg == 0x21) { m.Result = new IntPtr(3); return; } base.WndProc(ref m); }

        private void DrawArtwork(byte alpha)
        {
            var bounds = SystemInformation.VirtualScreen;
            if (artwork == null || drawnBounds != bounds)
            {
                artwork?.Dispose(); artwork = new LayeredSurface(bounds.Width, bounds.Height); drawnBounds = bounds;
                var g = artwork.Graphics; g.Clear(Color.Transparent); g.SmoothingMode = SmoothingMode.AntiAlias;
                g.TranslateTransform(-bounds.Left, -bounds.Top);
                foreach (var screen in Screen.AllScreens) PresentationTheme.DrawFrame(g, screen.Bounds);
                Paints++;
            }
            currentAlpha = alpha;
            artwork.Present(Handle, bounds.Left, bounds.Top, alpha);
        }

        protected override void Dispose(bool disposing) { if (disposing) { clock.Dispose(); artwork?.Dispose(); artwork = null; } base.Dispose(disposing); }
    }
}
