using System.Diagnostics;
using System.Drawing;
using System.Drawing.Drawing2D;
using System.Drawing.Imaging;
using System.Runtime.InteropServices;
using System.Windows.Forms;
using Microsoft.Win32.SafeHandles;

namespace AgyComputerUse;

internal enum PointerCue
{
    None = 0,
    Click = 1,
    ScrollUp = 2,
    ScrollDown = 3,
    ScrollLeft = 4,
    ScrollRight = 5,
    TypeKey = 6
}

// High-precision waitable timer with Stopwatch deadline compensation for native 120..240 Hz pacing.
internal sealed class HighResClock : IDisposable
{
    private readonly ManualResetEvent active = new(false), stop = new(false);
    private readonly EventWaitHandle timer = new(false, EventResetMode.AutoReset);
    private readonly Thread thread;
    private int queued;
    private int targetHz = 120;
    private volatile bool closed;
    internal bool HighResolution { get; }
    internal int TargetHz => Volatile.Read(ref targetHz);

    internal HighResClock(Action render, string threadName = "AGY pointer frame clock")
    {
        var handle = CreateWaitableTimerEx(IntPtr.Zero, null, 2, 0x1F0003);
        HighResolution = handle != IntPtr.Zero;
        if (handle == IntPtr.Zero) handle = CreateWaitableTimerEx(IntPtr.Zero, null, 0, 0x1F0003);
        if (handle == IntPtr.Zero) throw new DesktopError("PRESENTATION_UNAVAILABLE", "Frame pacing timer is unavailable.");
        var oldHandle = timer.SafeWaitHandle;
        timer.SafeWaitHandle = new SafeWaitHandle(handle, true);
        oldHandle.Dispose();

        thread = new Thread(() =>
        {
            long nextDeadline = 0;
            while (!closed && WaitHandle.WaitAny([stop, active]) != 0)
            {
                if (closed) break;
                var hz = Math.Clamp(Volatile.Read(ref targetHz), 60, 240);
                var periodTicks = Math.Max(1L, Stopwatch.Frequency / hz);
                var nowTicks = Stopwatch.GetTimestamp();
                if (nextDeadline <= nowTicks - periodTicks || nextDeadline > nowTicks + periodTicks * 4)
                    nextDeadline = nowTicks;

                if (Interlocked.Exchange(ref queued, 1) == 0)
                    PresentationDispatcher.Post(() => { Interlocked.Exchange(ref queued, 0); if (!closed) render(); });

                nextDeadline += periodTicks;
                var afterTicks = Stopwatch.GetTimestamp();
                var waitTicks = nextDeadline - afterTicks;
                long dueNs100 = waitTicks > 0
                    ? -Math.Max(1_500L, waitTicks * 10_000_000L / Stopwatch.Frequency)
                    : -1_500L;
                if (!SetWaitableTimer(timer.SafeWaitHandle, ref dueNs100, 0, IntPtr.Zero, IntPtr.Zero, false)) break;
                if (WaitHandle.WaitAny([stop, timer]) == 0) break;
            }
        }) { IsBackground = true, Priority = ThreadPriority.AboveNormal, Name = threadName };
        thread.Start();
    }

    internal void SetTargetHz(int hz) => Volatile.Write(ref targetHz, Math.Clamp(hz, 60, 240));
    internal void Wake() { if (!closed) active.Set(); }
    internal void Rest() { if (!closed) active.Reset(); }

    public void Dispose()
    {
        if (closed) return;
        closed = true;
        try { stop.Set(); } catch { }
        _ = thread.Join(800);
        try { timer.Dispose(); } catch { }
        try { active.Dispose(); } catch { }
        try { stop.Dispose(); } catch { }
    }

    [DllImport("kernel32.dll", EntryPoint = "CreateWaitableTimerExW", CharSet = CharSet.Unicode)]
    private static extern IntPtr CreateWaitableTimerEx(IntPtr security, string? name, uint flags, uint access);
    [DllImport("kernel32.dll")]
    private static extern bool SetWaitableTimer(SafeWaitHandle timer, ref long due, int period, IntPtr callback, IntPtr argument, bool resume);
}

// Small premultiplied-alpha sub-pixel vector pointer. The static display border is never animated.
internal sealed class PointerPresenter : Form
{
    private const int Side = 112, Inset = 44, AuraSide = 96, AuraOrigin = 36;
    private const double CueDurationMs = 420d;
    private readonly HighResClock clock;
    private readonly LayeredSurface layer;
    private readonly Graphics graphics;
    private readonly SolidBrush arrowInk = new(PresentationTheme.Ink);
    private readonly Pen arrowOutline = new(PresentationTheme.Ice, 1.35f) { LineJoin = LineJoin.Round };
    private readonly Pen ripplePen = new(PresentationTheme.Edge, 2f);
    private readonly Pen rippleRimPen = new(PresentationTheme.Ice, 1.2f);
    private readonly Pen cueHaloPen = new(PresentationTheme.Ice, 3.2f) { StartCap = LineCap.Round, EndCap = LineCap.Round, LineJoin = LineJoin.Round };
    private readonly Pen cueCorePen = new(PresentationTheme.Edge, 1.9f) { StartCap = LineCap.Round, EndCap = LineCap.Round, LineJoin = LineJoin.Round };
    private readonly PointF[] arrowPoly = new PointF[7];
    private Bitmap aura;
    private float renderedScale;
    private int currentDisplayHz = 120;
    private readonly Queue<double> intervals = new();
    private PointF origin, target, initialVelocity, initialAccel;
    private double moved, duration, cueAt = -1000, lastFrame, arcBend = 1;
    private PointerCue activeCue = PointerCue.None;
    private long frames, lastActiveTick;
    private PointF? lastVirtualPoint;
    private Rectangle? viewportClip;
    private int lastOsX = int.MinValue, lastOsY = int.MinValue;
    private bool driveOsCursor;
    private bool virtualCursorMode;
    private byte overlayAlpha = 255;
    private bool hidden = true;
    private bool resourcesReleased;
    internal static double Now => Stopwatch.GetTimestamp() * 1000d / Stopwatch.Frequency;
    internal Point CurrentScreenTip
    {
        get
        {
            var p = Sample(Now).Position;
            return new Point((int)Math.Round(p.X), (int)Math.Round(p.Y));
        }
    }

    internal PointerPresenter()
    {
        Text = "AGY animated pointer"; ShowInTaskbar = false; FormBorderStyle = FormBorderStyle.None;
        AutoScaleMode = AutoScaleMode.None; StartPosition = FormStartPosition.Manual; Size = new(Side, Side); TopMost = true;
        layer = new LayeredSurface(Side, Side);
        graphics = layer.Graphics;
        graphics.SmoothingMode = SmoothingMode.AntiAlias;
        graphics.PixelOffsetMode = PixelOffsetMode.HighQuality;
        Native.GetPhysicalCursorPos(out var point);
        origin = target = new(point.X, point.Y);
        var display = PresentationTheme.GetDisplayMetrics(new Point(point.X, point.Y));
        var initialScale = Math.Clamp(display.Scale, 1f, 2f);
        aura = BuildAuraBitmap(initialScale);
        renderedScale = initialScale;
        currentDisplayHz = display.RefreshHz;
        UpdatePenWidths(initialScale);
        clock = new HighResClock(Tick);
        clock.SetTargetHz(display.TargetClockHz);
    }

    private static Bitmap BuildAuraBitmap(float s)
    {
        var bmp = new Bitmap(AuraSide, AuraSide, PixelFormat.Format32bppPArgb);
        using var paint = Graphics.FromImage(bmp);
        paint.SmoothingMode = SmoothingMode.AntiAlias;
        const float ox = AuraOrigin, oy = AuraOrigin;
        var auraCenter = new PointF(ox + 4.5f * s, oy + 7.5f * s);
        var auraRadius = 19f * s;
        using var auraPath = new GraphicsPath();
        auraPath.AddEllipse(auraCenter.X - auraRadius, auraCenter.Y - auraRadius, auraRadius * 2f, auraRadius * 2f);
        using var auraBrush = new PathGradientBrush(auraPath)
        {
            CenterPoint = auraCenter,
            InterpolationColors = new ColorBlend
            {
                Positions = [0f, 0.55f, 1f],
                Colors =
                [
                    Color.FromArgb(0, 48, 174, 255),
                    Color.FromArgb(42, 58, 184, 255),
                    Color.FromArgb(125, 92, 205, 255)
                ]
            }
        };
        paint.FillPath(auraBrush, auraPath);
        return bmp;
    }

    private void UpdatePenWidths(float s)
    {
        arrowOutline.Width = 1.35f * s;
        ripplePen.Width = 2.0f * s;
        rippleRimPen.Width = 1.15f * s;
        cueHaloPen.Width = 3.1f * s;
        cueCorePen.Width = 1.85f * s;
    }

    private void SyncDisplayMetrics(Point point)
    {
        var display = PresentationTheme.GetDisplayMetrics(point);
        currentDisplayHz = display.RefreshHz;
        clock.SetTargetHz(display.TargetClockHz);
        var scale = Math.Clamp(display.Scale, 1f, 2f);
        if (Math.Abs(scale - renderedScale) < 0.05f) return;
        var next = BuildAuraBitmap(scale);
        aura.Dispose();
        aura = next;
        renderedScale = scale;
        UpdatePenWidths(scale);
    }

    protected override bool ShowWithoutActivation => true;
    protected override CreateParams CreateParams { get { var p = base.CreateParams; p.ExStyle |= 0x080800A0; return p; } }
    protected override void WndProc(ref Message message) { if (message.Msg == 0x84) { message.Result = new IntPtr(-1); return; } if (message.Msg == 0x21) { message.Result = new IntPtr(3); return; } base.WndProc(ref message); }

    internal void PromoteTopMost()
    {
        if (Visible) Native.SetWindowPos(Handle, new IntPtr(-1), 0, 0, 0, 0, 0x13);
    }

    private void SyncOsCursor(int x, int y, bool force = false)
    {
        if (!driveOsCursor || !ControlPresentation.Active || ControlPresentation.Paused) return;
        if (!force && x == lastOsX && y == lastOsY) return;
        lastOsX = x;
        lastOsY = y;
        Native.SetCursorPos(x, y);
    }

    internal void SetVirtualMode(bool virtualOnly)
    {
        virtualCursorMode = virtualOnly;
        if (virtualOnly) driveOsCursor = false;
        else viewportClip = null;
    }

    internal void SetViewportClip(Rectangle? clip)
    {
        viewportClip = clip;
        if (virtualCursorMode && clip is Rectangle c && !hidden && Visible)
        {
            var tip = CurrentScreenTip;
            if (c.Width <= 0 || c.Height <= 0 || !c.Contains(tip)) { Rest(); return; }
            try { Render(Now); } catch (DesktopError) { }
        }
    }

    internal int MovePointer(Point point, bool clicked, bool immediate = false, PointerCue cue = PointerCue.None, float targetSize = 28f, bool virtualOnly = false)
    {
        virtualCursorMode = virtualOnly;
        if (hidden) Wake(point, virtualOnly);
        if (hidden) return 0;
        SyncDisplayMetrics(point);
        overlayAlpha = 255;
        var now = Now;
        if (!virtualOnly && now - moved >= duration && Native.GetPhysicalCursorPos(out var realCur))
        {
            origin = target = new(realCur.X, realCur.Y);
        }
        driveOsCursor = !virtualOnly && Native.InteractiveDesktop();
        lastVirtualPoint = point;
        lastActiveTick = Environment.TickCount64;
        var resolvedCue = cue != PointerCue.None ? cue : (clicked ? PointerCue.Click : PointerCue.None);
        var current = Sample(now);
        var dx = point.X - current.Position.X;
        var dy = point.Y - current.Position.Y;
        var distance = Math.Sqrt(dx * dx + dy * dy);

        if (immediate || distance <= 1.5)
        {
            origin = target = point;
            initialVelocity = new();
            initialAccel = new();
            duration = 0;
            SyncOsCursor(point.X, point.Y, force: true);
            driveOsCursor = false;
            if (resolvedCue != PointerCue.None)
            {
                activeCue = resolvedCue;
                cueAt = now;
                clock.Wake();
            }
            else
            {
                Render(now);
            }
            PromoteTopMost();
            return 0;
        }

        origin = current.Position;
        target = point;
        var dEff = distance / Math.Max(1.0, renderedScale);
        var wEff = Math.Clamp(targetSize / Math.Max(1.0, renderedScale), 16.0, 140.0);
        duration = virtualOnly
            ? Math.Clamp(38.0 + 18.0 * Math.Log2(1.0 + dEff / wEff), 42.0, 135.0)
            : Math.Clamp(48.0 + 22.0 * Math.Log2(1.0 + dEff / wEff), 52.0, 165.0);
        arcBend = -arcBend;

        var vel = current.Velocity;
        var speed = Math.Sqrt(vel.X * vel.X + vel.Y * vel.Y);
        var maxSpeed = distance * 2.0 / duration;
        if (speed <= 1e-4)
        {
            initialVelocity = new();
            initialAccel = new();
        }
        else
        {
            var vClamp = Math.Min(1.0, maxSpeed / speed);
            var dot = (vel.X * dx + vel.Y * dy) / (speed * Math.Max(1.0, distance));
            var vDamp = dot < 0 ? vClamp * 0.3 : vClamp;
            initialVelocity = new((float)(vel.X * vDamp), (float)(vel.Y * vDamp));

            var acc = current.Accel;
            var accMag = Math.Sqrt(acc.X * acc.X + acc.Y * acc.Y);
            var maxAcc = distance * 8.0 / (duration * duration);
            var aClamp = accMag > 1e-6 ? Math.Min(1.0, maxAcc / accMag) * (dot < 0 ? 0.2 : 1.0) : 0.0;
            initialAccel = new((float)(acc.X * aClamp), (float)(acc.Y * aClamp));
        }

        moved = now;
        if (resolvedCue != PointerCue.None)
        {
            activeCue = resolvedCue;
            cueAt = now + duration;
        }
        PromoteTopMost();
        clock.Wake();
        return (int)Math.Ceiling(duration);
    }

    internal void TriggerCue(PointerCue cue)
    {
        if (hidden || cue == PointerCue.None) return;
        activeCue = cue;
        cueAt = Now;
        clock.Wake();
    }

    // C2-continuous 6-DOF Quintic Hermite (Minimum-Jerk from rest) + C1-zero-endpoint lateral arc.
    private (PointF Position, PointF Velocity, PointF Accel) Sample(double now)
    {
        var T = duration;
        var t = T <= 0 ? 1.0 : Math.Clamp((now - moved) / T, 0.0, 1.0);
        if (t >= 1.0) return (target, new(), new());

        double dx = target.X - origin.X, dy = target.Y - origin.Y;
        double u0x = initialVelocity.X * T, u0y = initialVelocity.Y * T;
        double w0x = initialAccel.X * T * T, w0y = initialAccel.Y * T * T;

        double c3x = 10.0 * dx - 6.0 * u0x - 1.5 * w0x;
        double c4x = -15.0 * dx + 8.0 * u0x + 1.5 * w0x;
        double c5x = 6.0 * dx - 3.0 * u0x - 0.5 * w0x;

        double c3y = 10.0 * dy - 6.0 * u0y - 1.5 * w0y;
        double c4y = -15.0 * dy + 8.0 * u0y + 1.5 * w0y;
        double c5y = 6.0 * dy - 3.0 * u0y - 0.5 * w0y;

        double px = origin.X + t * (u0x + t * (0.5 * w0x + t * (c3x + t * (c4x + t * c5x))));
        double py = origin.Y + t * (u0y + t * (0.5 * w0y + t * (c3y + t * (c4y + t * c5y))));

        double vx = (u0x + t * (w0x + t * (3.0 * c3x + t * (4.0 * c4x + 5.0 * t * c5x)))) / T;
        double vy = (u0y + t * (w0y + t * (3.0 * c3y + t * (4.0 * c4y + 5.0 * t * c5y)))) / T;

        double invT2 = 1.0 / (T * T);
        double ax = (w0x + t * (6.0 * c3x + t * (12.0 * c4x + 20.0 * t * c5x))) * invT2;
        double ay = (w0y + t * (6.0 * c3y + t * (12.0 * c4y + 20.0 * t * c5y))) * invT2;

        var dist = Math.Sqrt(dx * dx + dy * dy);
        if (dist > 24.0)
        {
            var nx = -dy / dist;
            var ny = dx / dist;
            var amp = Math.Min(16.0, dist * 0.042) * arcBend;
            var omt = 1.0 - t;
            var bow = 16.0 * t * t * omt * omt * amp;
            var dbow = 32.0 * t * omt * (1.0 - 2.0 * t) * amp / T;
            var ddbow = 32.0 * (1.0 - 6.0 * t + 6.0 * t * t) * amp * invT2;
            px += nx * bow; py += ny * bow;
            vx += nx * dbow; vy += ny * dbow;
            ax += nx * ddbow; ay += ny * ddbow;
        }
        return (new((float)px, (float)py), new((float)vx, (float)vy), new((float)ax, (float)ay));
    }

    internal void Wake(Point? initialTarget = null, bool virtualOnly = false)
    {
        if (CursorOverlay.HasEnabledProfile) { Rest(); return; }
        virtualCursorMode = virtualOnly;
        if (virtualOnly) driveOsCursor = false;
        overlayAlpha = 255;
        if (virtualOnly && initialTarget == null)
        {
            // In browser virtual-cursor mode, wait until a browser cue target arrives so no cursor spawns over the user's personal mouse.
            return;
        }
        if (!hidden) { PromoteTopMost(); return; }
        if (virtualOnly)
        {
            if (lastVirtualPoint is PointF recentVirt && Environment.TickCount64 - lastActiveTick < 15000)
                origin = target = recentVirt;
            else if (initialTarget is Point initPt)
                origin = target = new(Math.Max(0, initPt.X - 96), Math.Max(0, initPt.Y - 64));
        }
        else if (Native.GetPhysicalCursorPos(out var cur))
        {
            origin = target = new(cur.X, cur.Y);
        }
        else if (lastVirtualPoint is PointF recent && Environment.TickCount64 - lastActiveTick < 8000)
        {
            origin = target = recent;
        }
        SyncDisplayMetrics(new Point((int)Math.Round(origin.X), (int)Math.Round(origin.Y)));
        initialVelocity = new();
        initialAccel = new();
        duration = 0;
        hidden = false;
        Render(Now);
        if (!Visible) Show();
        PromoteTopMost();
    }

    internal void SetAlpha(byte alpha)
    {
        if (hidden || !Visible || overlayAlpha == alpha) return;
        overlayAlpha = alpha;
        try { Render(Now); } catch (DesktopError) { }
    }

    internal void Rest()
    {
        hidden = true;
        driveOsCursor = false;
        overlayAlpha = 255;
        activeCue = PointerCue.None;
        cueAt = -1000;
        clock.Rest();
        if (Visible) Hide();
    }

    private void Tick()
    {
        if ((!ControlPresentation.Active && overlayAlpha == 0) || CursorOverlay.HasEnabledProfile || hidden) { Rest(); return; }
        if (virtualCursorMode && !ControlPresentation.CanRenderBrowserOverlay()) { Rest(); return; }
        var now = Now;
        try { Render(now); } catch (DesktopError) { ControlPresentation.Stop(); return; }
        if (now - moved >= duration && (cueAt < 0 || now - cueAt >= CueDurationMs)) clock.Rest();
    }

    private void FillArrowPolygon(float ox, float oy, float s)
    {
        arrowPoly[0] = new(ox, oy);
        arrowPoly[1] = new(ox, oy + 15.2f * s);
        arrowPoly[2] = new(ox + 3.6f * s, oy + 11.8f * s);
        arrowPoly[3] = new(ox + 6.4f * s, oy + 17.5f * s);
        arrowPoly[4] = new(ox + 8.7f * s, oy + 16.4f * s);
        arrowPoly[5] = new(ox + 5.9f * s, oy + 10.7f * s);
        arrowPoly[6] = new(ox + 11.0f * s, oy + 10.7f * s);
        graphics.FillPolygon(arrowInk, arrowPoly);
        graphics.DrawPolygon(arrowOutline, arrowPoly);
    }

    private void DrawCue(double elapsed, float cx, float cy, float s)
    {
        var t = Math.Clamp(elapsed / CueDurationMs, 0.0, 1.0);
        if (activeCue == PointerCue.Click)
        {
            var ease = 1.0 - Math.Pow(1.0 - t, 2.2);
            var radius = (float)((6.5 + 22.5 * ease) * Math.Min(1.35f, s));
            var alpha = (int)Math.Clamp(195 * (1.0 - t), 1, 255);
            ripplePen.Color = Color.FromArgb(alpha, PresentationTheme.Edge);
            graphics.DrawEllipse(ripplePen, cx - radius, cy - radius, radius * 2f, radius * 2f);
            if (t < 0.65)
            {
                var rInner = radius * 0.68f;
                rippleRimPen.Color = Color.FromArgb((int)Math.Clamp(130 * (1.0 - t / 0.65), 1, 255), PresentationTheme.Ice);
                graphics.DrawEllipse(rippleRimPen, cx - rInner, cy - rInner, rInner * 2f, rInner * 2f);
            }
            return;
        }

        if (activeCue == PointerCue.TypeKey)
        {
            for (var ring = 0; ring < 2; ring++)
            {
                var rt = Math.Clamp((t - ring * 0.18) / 0.82, 0.0, 1.0);
                if (rt <= 0 || rt >= 1) continue;
                var radius = (float)((5.5 + 13.5 * rt) * Math.Min(1.3f, s));
                var alpha = (int)Math.Clamp(180 * Math.Sin(Math.PI * rt), 1, 255);
                ripplePen.Color = Color.FromArgb(alpha, PresentationTheme.Edge);
                graphics.DrawEllipse(ripplePen, cx - radius, cy - radius, radius * 2f, radius * 2f);
            }
            return;
        }

        var (dx, dy) = activeCue switch
        {
            PointerCue.ScrollUp => (0f, -1f),
            PointerCue.ScrollDown => (0f, 1f),
            PointerCue.ScrollLeft => (-1f, 0f),
            PointerCue.ScrollRight => (1f, 0f),
            _ => (0f, 0f)
        };
        if (dx == 0f && dy == 0f) return;

        // Animated dual directional scroll chevrons offset cleanly beside the pointer tip inside 112x112.
        float px = -dy, py = dx;
        float baseX = cx + 15f * s, baseY = cy + 8f * s;
        float wing = 4.2f * s;
        for (var idx = 0; idx < 2; idx++)
        {
            var localT = Math.Clamp((t - idx * 0.14) / 0.86, 0.0, 1.0);
            if (localT <= 0 || localT >= 1) continue;
            var alpha = (int)Math.Clamp(225 * Math.Sin(Math.PI * localT), 1, 255);
            var travel = (float)((-4.5 + 11.0 * localT + idx * 4.8) * s);
            float tipX = baseX + dx * travel, tipY = baseY + dy * travel;
            var p1 = new PointF(tipX - dx * wing + px * wing, tipY - dy * wing + py * wing);
            var p2 = new PointF(tipX, tipY);
            var p3 = new PointF(tipX - dx * wing - px * wing, tipY - dy * wing - py * wing);
            PointF[] chev = [p1, p2, p3];
            cueHaloPen.Color = Color.FromArgb((int)(alpha * 0.72), PresentationTheme.Ice);
            cueCorePen.Color = Color.FromArgb(alpha, PresentationTheme.Edge);
            graphics.DrawLines(cueHaloPen, chev);
            graphics.DrawLines(cueCorePen, chev);
        }
    }

    private void Render(double now)
    {
        var p = Sample(now).Position;
        var ix = (int)Math.Round(p.X);
        var iy = (int)Math.Round(p.Y);
        if (driveOsCursor)
        {
            if (now - moved < duration)
                SyncOsCursor(ix, iy);
            else
            {
                SyncOsCursor((int)Math.Round(target.X), (int)Math.Round(target.Y), force: true);
                driveOsCursor = false;
            }
        }
        var fx = p.X - ix;
        var fy = p.Y - iy;
        var left = ix - Inset;
        var top = iy - Inset;

        graphics.Clear(Color.Transparent);
        var clipped = false;
        if (virtualCursorMode && viewportClip is Rectangle cr && cr.Width > 0 && cr.Height > 0)
        {
            if (!cr.Contains(ix, iy)) { Rest(); return; }
            var localClip = new Rectangle(cr.Left - left, cr.Top - top, cr.Width, cr.Height);
            if (localClip.Left > 0 || localClip.Top > 0 || localClip.Right < Side || localClip.Bottom < Side)
            {
                graphics.SetClip(localClip);
                clipped = true;
            }
        }
        try
        {
            graphics.DrawImage(aura, Inset - AuraOrigin, Inset - AuraOrigin, aura.Width, aura.Height);
            var tipX = Inset + fx;
            var tipY = Inset + fy;
            if (cueAt > 0 && now - cueAt is >= 0 and < CueDurationMs && activeCue != PointerCue.None)
            {
                DrawCue(now - cueAt, tipX, tipY, renderedScale);
            }
            if (virtualCursorMode || !Native.InteractiveDesktop())
                FillArrowPolygon(tipX, tipY, renderedScale);
        }
        finally
        {
            if (clipped) graphics.ResetClip();
        }
        layer.Present(Handle, left, top, overlayAlpha);
        if (lastFrame > 0 && now - lastFrame < 100) { intervals.Enqueue(now - lastFrame); if (intervals.Count > 240) intervals.Dequeue(); }
        lastFrame = now;
        frames++;
    }

    internal object Metrics()
    {
        var sorted = intervals.Order().ToArray();
        return new
        {
            renderer = virtualCursorMode
                ? "virtual browser pointer + 112x112 premultiplied-alpha surface (OS mouse untouched)"
                : "hardware OS cursor + 112x112 premultiplied-alpha aura/cue surface",
            drives_os_cursor = !virtualCursorMode,
            cursor_mode = virtualCursorMode ? "browser_virtual" : "desktop_os_cursor",
            thread = "dedicated presentation STA",
            pointer_fill = "#111111",
            pointer_outline = "#F7FCFF",
            pointer_accent = PresentationTheme.EdgeHex,
            upload_width = Side,
            upload_height = Side,
            uploaded_frames = frames,
            motion_active = Now - moved < duration,
            display_hz = currentDisplayHz,
            target_hz = clock.TargetHz,
            high_resolution_clock = clock.HighResolution,
            sample_count = sorted.Length,
            median_submit_interval_ms = sorted.Length == 0 ? (double?)null : Math.Round(sorted[sorted.Length / 2], 2),
            p95_submit_interval_ms = sorted.Length == 0 ? (double?)null : Math.Round(sorted[(int)((sorted.Length - 1) * .95)], 2),
            note = "Submission timing only; not measured display FPS. RAM counters."
        };
    }

    protected override void Dispose(bool disposing)
    {
        if (disposing && !resourcesReleased)
        {
            resourcesReleased = true;
            clock.Dispose();
            arrowInk.Dispose();
            arrowOutline.Dispose();
            ripplePen.Dispose();
            rippleRimPen.Dispose();
            cueHaloPen.Dispose();
            cueCorePen.Dispose();
            layer.Dispose();
            aura.Dispose();
        }
        base.Dispose(disposing);
    }
}
