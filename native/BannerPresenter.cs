using System.Drawing;
using System.Drawing.Drawing2D;
using System.Windows.Forms;

namespace AgyComputerUse;

// Dedicated lightweight premultiplied-alpha top status pill so dynamic action captions never repaint the fullscreen border.
internal sealed class BannerPresenter : Form
{
    private LayeredSurface? surface;
    private Rectangle surfaceBounds;
    private string? drawnCaption;
    private byte lastAlpha = 255;
    private bool released;

    internal BannerPresenter()
    {
        Text = "AGY status banner";
        ShowInTaskbar = false;
        FormBorderStyle = FormBorderStyle.None;
        AutoScaleMode = AutoScaleMode.None;
        StartPosition = FormStartPosition.Manual;
        TopMost = true;
    }

    protected override bool ShowWithoutActivation => true;
    protected override CreateParams CreateParams { get { var p = base.CreateParams; p.ExStyle |= 0x080800A0; return p; } }
    protected override void WndProc(ref Message m)
    {
        if (m.Msg == 0x84) { m.Result = new IntPtr(-1); return; }
        if (m.Msg == 0x21) { m.Result = new IntPtr(3); return; }
        base.WndProc(ref m);
    }

    internal void ShowBanner(string? caption, byte alpha = 255, Rectangle? monitorBounds = null)
    {
        var mon = monitorBounds is Rectangle b && b.Width > 0 && b.Height > 0
            ? b
            : (Screen.PrimaryScreen?.Bounds ?? new Rectangle(0, 0, 1920, 1080));
        var scale = PresentationTheme.MonitorScale(mon);
        var w = Math.Min(mon.Width, (int)Math.Round(720 * scale));
        var h = Math.Min(mon.Height, (int)Math.Round(96 * scale));
        var x = mon.Left + (mon.Width - w) / 2;
        var y = mon.Top;
        var target = new Rectangle(x, y, Math.Max(64, w), Math.Max(40, h));

        var needsPaint = surface == null || surfaceBounds != target || drawnCaption != caption;
        if (needsPaint)
        {
            if (surface == null || surface.Width != target.Width || surface.Height != target.Height)
            {
                surface?.Dispose();
                surface = new LayeredSurface(target.Width, target.Height);
            }
            surfaceBounds = target;
            drawnCaption = caption;
            var g = surface.Graphics;
            g.Clear(Color.Transparent);
            g.SmoothingMode = SmoothingMode.AntiAlias;
            PresentationTheme.DrawLabel(g, new Rectangle(0, 0, target.Width, target.Height), caption, scale);
        }

        if (needsPaint || lastAlpha != alpha || !Visible)
        {
            lastAlpha = alpha;
            surface!.Present(Handle, target.Left, target.Top, alpha);
        }
        if (!Visible) Show();
        Native.SetWindowPos(Handle, new IntPtr(-1), 0, 0, 0, 0, 0x13);
    }

    internal void SetAlpha(byte alpha)
    {
        if (!Visible || surface == null || lastAlpha == alpha) return;
        lastAlpha = alpha;
        surface.Present(Handle, surfaceBounds.Left, surfaceBounds.Top, alpha);
    }

    internal void Rest()
    {
        if (Visible) Hide();
        lastAlpha = 255;
    }

    protected override void Dispose(bool disposing)
    {
        if (disposing && !released)
        {
            released = true;
            surface?.Dispose();
            surface = null;
        }
        base.Dispose(disposing);
    }
}
