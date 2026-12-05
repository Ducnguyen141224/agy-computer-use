using System.Diagnostics;
using System.Drawing;
using System.Drawing.Drawing2D;
using System.Drawing.Imaging;
using System.Windows.Forms;

namespace AgyComputerUse;

// Compact per-pixel-alpha target highlight box (no full-screen repaint, no magenta key).
internal sealed class HighlightPresenter : Form
{
    internal const int Pad = 12;
    private const double DesktopHoldMs = 1100d;
    private const double VirtualHoldMs = 580d;
    private const double FadeMs = 220d;
    private const byte SteadyAlpha = 215;
    private readonly HighResClock clock;
    private LayeredSurface? surface;
    private Rectangle targetBounds;
    private Rectangle? viewportClip;
    private double holdMs = DesktopHoldMs;
    private double startedAt;
    private byte lastAlpha = 255;
    private bool hidden = true;
    private bool released;

    private static double Now => Stopwatch.GetTimestamp() * 1000d / Stopwatch.Frequency;

    internal HighlightPresenter()
    {
        Text = "AGY target highlight"; ShowInTaskbar = false; FormBorderStyle = FormBorderStyle.None;
        AutoScaleMode = AutoScaleMode.None; StartPosition = FormStartPosition.Manual; TopMost = true;
        clock = new HighResClock(Tick, "AGY highlight clock");
    }

    protected override bool ShowWithoutActivation => true;
    protected override CreateParams CreateParams { get { var p = base.CreateParams; p.ExStyle |= 0x080800A0; return p; } }
    protected override void WndProc(ref Message m)
    {
        if (m.Msg == 0x84) { m.Result = new IntPtr(-1); return; }
        if (m.Msg == 0x21) { m.Result = new IntPtr(3); return; }
        base.WndProc(ref m);
    }

    internal static void PaintFrame(Graphics g, int surfaceWidth, int surfaceHeight, float opacity)
    {
        g.Clear(Color.Transparent);
        g.SmoothingMode = SmoothingMode.AntiAlias;
        var box = new RectangleF(Pad, Pad, Math.Max(2f, surfaceWidth - Pad * 2 - 1), Math.Max(2f, surfaceHeight - Pad * 2 - 1));
        var baseCorner = Math.Clamp(Math.Min(box.Width, box.Height) * 0.3f, 2f, 6f);
        for (var spread = 6; spread >= 1; spread--)
        {
            var a = (int)Math.Clamp(42 * opacity * Math.Exp(-spread / 2.5), 0, 255);
            if (a <= 0) continue;
            using var glow = new Pen(Color.FromArgb(a, PresentationTheme.Aura), 2f);
            using var path = new GraphicsPath();
            var r = RectangleF.Inflate(box, spread, spread);
            var rc = Math.Min(baseCorner + spread, Math.Min(r.Width, r.Height) / 2f);
            path.AddRoundedRectangle(r, new SizeF(rc, rc));
            g.DrawPath(glow, path);
        }
        using var edge = new Pen(Color.FromArgb((int)Math.Clamp(235 * opacity, 0, 255), PresentationTheme.Edge), 2.2f);
        using var frame = new GraphicsPath();
        frame.AddRoundedRectangle(box, new SizeF(baseCorner, baseCorner));
        g.DrawPath(edge, frame);
    }

    internal static Bitmap RenderToBitmap(int width, int height, float opacity = 1f)
    {
        var w = Math.Clamp(width + Pad * 2, Pad * 2 + 4, 2400);
        var h = Math.Clamp(height + Pad * 2, Pad * 2 + 4, 1600);
        var bmp = new Bitmap(w, h, PixelFormat.Format32bppPArgb);
        using var g = Graphics.FromImage(bmp);
        PaintFrame(g, w, h, opacity);
        return bmp;
    }

    internal void SetViewportClip(Rectangle? clip)
    {
        viewportClip = clip;
        if (clip is Rectangle c && !hidden && targetBounds.Width > 0)
        {
            var hit = Rectangle.Intersect(targetBounds, c);
            if (hit.Width <= 2 || hit.Height <= 2) Rest();
        }
    }

    internal void Flash(Rectangle bounds, bool virtualMode = false)
    {
        if (CursorOverlay.HasEnabledProfile || bounds.Width <= 0 || bounds.Height <= 0) { Rest(); return; }
        var limitRect = virtualMode && viewportClip is Rectangle vc && vc.Width > 0 && vc.Height > 0
            ? Rectangle.Intersect(vc, SystemInformation.VirtualScreen)
            : SystemInformation.VirtualScreen;
        var clamped = Rectangle.Intersect(bounds, limitRect);
        if (clamped.Width <= 2 || clamped.Height <= 2) { Rest(); return; }
        holdMs = virtualMode ? VirtualHoldMs : DesktopHoldMs;
        var sameBox = !hidden && targetBounds == clamped && surface != null;
        targetBounds = clamped;
        startedAt = Now;
        var w = Math.Min(clamped.Width + Pad * 2, 2400);
        var h = Math.Min(clamped.Height + Pad * 2, 1600);
        if (!sameBox)
        {
            if (surface == null || surface.Width != w || surface.Height != h)
            {
                surface?.Dispose();
                surface = new LayeredSurface(w, h);
            }
            PaintFrame(surface.Graphics, surface.Width, surface.Height, 1f);
        }
        hidden = false;
        var display = PresentationTheme.GetDisplayMetrics(clamped);
        clock.SetTargetHz(display.TargetClockHz);
        PresentAlpha(SteadyAlpha);
        if (!Visible) Show();
        Native.SetWindowPos(Handle, new IntPtr(-1), 0, 0, 0, 0, 0x13);
        clock.Wake();
    }

    internal void Rest()
    {
        hidden = true;
        clock.Rest();
        if (Visible) Hide();
    }

    private void Tick()
    {
        if (hidden || !ControlPresentation.Active || CursorOverlay.HasEnabledProfile) { Rest(); return; }
        if (viewportClip is Rectangle vc && (vc.Width <= 0 || vc.Height <= 0 || !ControlPresentation.CanRenderBrowserOverlay())) { Rest(); return; }
        var elapsed = Now - startedAt;
        if (elapsed < holdMs)
        {
            if (lastAlpha != SteadyAlpha)
            {
                try { PresentAlpha(SteadyAlpha); } catch (DesktopError) { Rest(); }
            }
            return;
        }
        var fadeElapsed = elapsed - holdMs;
        if (fadeElapsed >= FadeMs) { Rest(); return; }
        var alpha = (byte)Math.Clamp((int)Math.Round(SteadyAlpha * Math.Pow(1d - fadeElapsed / FadeMs, 1.35)), 1, SteadyAlpha);
        if (alpha == lastAlpha) return;
        try { PresentAlpha(alpha); } catch (DesktopError) { Rest(); }
    }

    private void PresentAlpha(byte alpha)
    {
        lastAlpha = alpha;
        surface?.Present(Handle, targetBounds.Left - Pad, targetBounds.Top - Pad, alpha);
    }

    protected override void Dispose(bool disposing)
    {
        if (disposing && !released)
        {
            released = true;
            clock.Dispose();
            surface?.Dispose();
            surface = null;
        }
        base.Dispose(disposing);
    }
}
