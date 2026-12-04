using System.Drawing;
using System.Drawing.Drawing2D;
using System.Drawing.Text;
using System.Runtime.InteropServices;

namespace AgyComputerUse;

internal static class PresentationTheme
{
    internal const string EdgeHex = "#31A8FF";
    internal const string IceHex = "#F7FCFF";
    internal static readonly Color Edge = Color.FromArgb(49, 168, 255);
    internal static readonly Color Aura = Color.FromArgb(22, 139, 255);
    internal static readonly Color Ink = Color.FromArgb(17, 17, 17);
    internal static readonly Color Ice = Color.FromArgb(247, 252, 255);
    internal static readonly Color LabelTop = Color.FromArgb(8, 113, 189);
    internal static readonly Color LabelBottom = Color.FromArgb(8, 92, 167);
    private static readonly Color CodexGlow = Color.FromArgb(48, 174, 255);
    private static readonly Color CodexRim = Color.FromArgb(118, 212, 255);
    private static readonly Color PillTop = Color.FromArgb(236, 62, 168, 255);
    private static readonly Color PillBottom = Color.FromArgb(242, 28, 132, 240);
    private static readonly Color PillRim = Color.FromArgb(220, 165, 232, 255);
    private static readonly object metricsGate = new();
    private static IntPtr cachedMonitor;
    private static long cachedMonitorTick;
    private static DisplayMetrics cachedMetrics;

    internal readonly record struct DisplayMetrics(Rectangle Bounds, float Scale, int RefreshHz, int TargetClockHz);

    internal static DisplayMetrics GetDisplayMetrics(Point pt)
    {
        try
        {
            var hmon = MonitorFromPoint(new Native.Point(pt.X, pt.Y), 2);
            var now = Environment.TickCount64;
            lock (metricsGate)
            {
                if (hmon != IntPtr.Zero && hmon == cachedMonitor && now - cachedMonitorTick < 2000)
                    return cachedMetrics;
            }

            var bounds = Screen.PrimaryScreen?.Bounds ?? new Rectangle(0, 0, 1920, 1080);
            var scale = 1f;
            var rawHz = 120;
            if (hmon != IntPtr.Zero)
            {
                if (GetDpiForMonitor(hmon, 0, out var dpiX, out _) == 0 && dpiX >= 96)
                    scale = Math.Clamp(dpiX / 96f, 1f, 3f);

                var info = new MonitorInfoEx { Size = Marshal.SizeOf<MonitorInfoEx>() };
                if (GetMonitorInfoW(hmon, ref info))
                {
                    bounds = Rectangle.FromLTRB(info.Left, info.Top, info.Right, info.Bottom);
                    var dm = new DevMode { dmSize = (ushort)Marshal.SizeOf<DevMode>() };
                    if (EnumDisplaySettingsW(info.DeviceName, -1, ref dm) && dm.dmDisplayFrequency > 1)
                        rawHz = (int)dm.dmDisplayFrequency;
                }
            }
            var refreshHz = Math.Clamp(rawHz, 60, 240);
            var targetClockHz = Math.Clamp(Math.Max(120, refreshHz), 120, 240);
            var result = new DisplayMetrics(bounds, scale, refreshHz, targetClockHz);
            lock (metricsGate)
            {
                cachedMonitor = hmon;
                cachedMonitorTick = now;
                cachedMetrics = result;
            }
            return result;
        }
        catch
        {
            var fallback = Screen.PrimaryScreen?.Bounds ?? new Rectangle(0, 0, 1920, 1080);
            return new DisplayMetrics(fallback, 1f, 120, 120);
        }
    }

    internal static DisplayMetrics GetDisplayMetrics(Rectangle rect) =>
        GetDisplayMetrics(new Point(rect.Left + Math.Max(1, rect.Width / 2), rect.Top + Math.Max(1, rect.Height / 2)));

    internal static float MonitorScale(Rectangle monitorBounds) => GetDisplayMetrics(monitorBounds).Scale;

    internal static void DrawFrame(Graphics g, Rectangle bounds)
    {
        var scale = MonitorScale(bounds);
        var maxInset = Math.Max(36, (int)Math.Round(56 * scale));
        var edgeInset = Math.Max(1, (int)Math.Round(1.5f * scale));
        var span = Math.Max(1f, maxInset - edgeInset);
        var rimCutoff = 6f * scale;

        // Top-center radiant wash behind the top capsule pill, matching Codex's top glow.
        var washHalfW = Math.Min(bounds.Width * 0.45f, 340f * scale);
        var washH = 72f * scale;
        if (bounds.Width > 40 && bounds.Height > 40)
        {
            g.SetClip(bounds);
            using var washPath = new GraphicsPath();
            washPath.AddEllipse(bounds.Left + bounds.Width / 2f - washHalfW, bounds.Top - washH, washHalfW * 2f, washH * 2f);
            using var washBrush = new PathGradientBrush(washPath)
            {
                CenterPoint = new PointF(bounds.Left + bounds.Width / 2f, bounds.Top + 1f),
                CenterColor = Color.FromArgb(72, 74, 190, 255),
                SurroundColors = [Color.FromArgb(0, 48, 174, 255)]
            };
            g.FillPath(washBrush, washPath);
            g.ResetClip();
        }

        // Smooth atmospheric inner glow fading into the desktop through per-pixel alpha.
        for (var inset = maxInset; inset >= 2; inset--)
        {
            var dist = Math.Max(0f, inset - edgeInset);
            var t = Math.Clamp(dist / span, 0.0, 1.0);
            var alpha = (int)Math.Round(132 * Math.Pow(1.0 - t, 2.35));
            if (alpha <= 0) continue;
            var glowBase = dist <= rimCutoff ? Color.FromArgb(82, 196, 255) : CodexGlow;
            using var pen = new Pen(Color.FromArgb(alpha, glowBase), 1.9f * scale);
            var rect = new RectangleF(bounds.Left + inset, bounds.Top + inset, bounds.Width - inset * 2 - 1, bounds.Height - inset * 2 - 1);
            if (rect.Width <= 4 || rect.Height <= 4) continue;
            var radius = Math.Max(2f, (6f - inset / (9f * scale)) * scale);
            using var shape = new GraphicsPath(); shape.AddRoundedRectangle(rect, new SizeF(radius, radius)); g.DrawPath(pen, shape);
        }

        var edgeRect = new RectangleF(bounds.Left + edgeInset, bounds.Top + edgeInset, bounds.Width - edgeInset * 2 - 1, bounds.Height - edgeInset * 2 - 1);
        using var edge = new Pen(Color.FromArgb(245, CodexRim), 2.0f * scale);
        using var outline = new GraphicsPath(); outline.AddRoundedRectangle(edgeRect, new SizeF(5f * scale, 5f * scale)); g.DrawPath(edge, outline);
    }

    internal static Rectangle DrawLabel(Graphics g, Rectangle primary, string? customText = null, float? scaleOverride = null)
    {
        var scale = scaleOverride ?? MonitorScale(primary);
        var caption = string.IsNullOrWhiteSpace(customText) ? "AGY đang điều khiển  ·  ESC để dừng" : customText;
        var width = (int)Math.Round(Math.Clamp(284 + Math.Max(0, caption.Length - 36) * 7, 284, 520) * scale);
        var height = (int)Math.Round(34 * scale);
        var topOffset = (int)Math.Round(18 * scale);
        var label = new Rectangle(primary.Left + (primary.Width - width) / 2, primary.Top + topOffset, width, height);
        var maxSpread = Math.Max(14, (int)Math.Round(20 * scale));
        var pillCorner = (int)Math.Round(12 * scale);
        for (var spread = maxSpread; spread >= 1; spread--)
        {
            var t = (double)(spread - 1) / Math.Max(1, maxSpread - 1);
            var alpha = (int)Math.Round(46 * Math.Pow(1.0 - t, 2.1));
            if (alpha <= 0) continue;
            using var shadow = new Pen(Color.FromArgb(alpha, CodexGlow), 2.0f * scale);
            var corner = pillCorner + spread;
            using var glow = new GraphicsPath(); glow.AddRoundedRectangle(Rectangle.Inflate(label, spread, spread), new Size(corner, corner)); g.DrawPath(shadow, glow);
        }
        using var path = new GraphicsPath(); path.AddRoundedRectangle(label, new Size(pillCorner, pillCorner));
        using var fill = new LinearGradientBrush(label, PillTop, PillBottom, LinearGradientMode.Vertical); g.FillPath(fill, path);
        using var rim = new Pen(PillRim, 1.2f * scale); g.DrawPath(rim, path);
        g.TextRenderingHint = TextRenderingHint.AntiAliasGridFit;
        using var font = new Font("Segoe UI", 12.5f * scale, FontStyle.Regular, GraphicsUnit.Pixel);
        using var text = new SolidBrush(Color.White);
        using var format = new StringFormat
        {
            Alignment = StringAlignment.Center,
            LineAlignment = StringAlignment.Center,
            Trimming = StringTrimming.EllipsisCharacter,
            FormatFlags = StringFormatFlags.NoWrap
        };
        var textRect = Rectangle.Inflate(label, -(int)Math.Round(12 * scale), 0);
        g.DrawString(caption, font, text, textRect, format);
        return label;
    }

    internal static string ActionCaption(string verb, string? target = null)
    {
        var clean = string.IsNullOrWhiteSpace(target) ? "" : target.Replace('\r', ' ').Replace('\n', ' ').Trim();
        if (clean.Length > 22) clean = clean[..21].TrimEnd() + "…";
        return string.IsNullOrEmpty(clean)
            ? $"AGY {verb}  ·  ESC để dừng"
            : $"AGY {verb} {clean}  ·  ESC để dừng";
    }

    [StructLayout(LayoutKind.Sequential, CharSet = CharSet.Unicode)]
    private struct MonitorInfoEx
    {
        public int Size;
        public int Left, Top, Right, Bottom;
        public int WorkLeft, WorkTop, WorkRight, WorkBottom;
        public uint Flags;
        [MarshalAs(UnmanagedType.ByValTStr, SizeConst = 32)] public string DeviceName;
    }

    [StructLayout(LayoutKind.Explicit, Size = 220, CharSet = CharSet.Unicode)]
    private struct DevMode
    {
        [FieldOffset(68)] public ushort dmSize;
        [FieldOffset(172)] public uint dmPelsWidth;
        [FieldOffset(176)] public uint dmPelsHeight;
        [FieldOffset(184)] public uint dmDisplayFrequency;
    }

    [DllImport("user32.dll")] private static extern IntPtr MonitorFromPoint(Native.Point pt, uint flags);
    [DllImport("user32.dll", CharSet = CharSet.Unicode)] private static extern bool GetMonitorInfoW(IntPtr hMonitor, ref MonitorInfoEx lpmi);
    [DllImport("user32.dll", CharSet = CharSet.Unicode)] private static extern bool EnumDisplaySettingsW(string lpszDeviceName, int iModeNum, ref DevMode lpDevMode);
    [DllImport("shcore.dll")] private static extern int GetDpiForMonitor(IntPtr hmonitor, int dpiType, out uint dpiX, out uint dpiY);
}
