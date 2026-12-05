using System.Diagnostics;
using System.Drawing;
using System.Drawing.Drawing2D;
using System.Drawing.Imaging;
using System.Drawing.Text;
using System.Text.Json;
using System.Windows.Automation;

namespace AgyComputerUse;

internal sealed partial class DesktopService
{
    internal sealed record MarkEntry(int Mark, int ScreenX, int ScreenY, Rectangle ScreenBounds, string Ref, string Role, string Name);

    internal static (List<MarkEntry> Entries, object[] PublicMarks) AnnotateBitmap(
        Bitmap bitmap,
        Rectangle sourceScreenRect,
        IReadOnlyList<(string Ref, string Role, string Name, System.Windows.Rect Bounds)> controls,
        int maxMarks,
        IReadOnlyDictionary<string, string>? hints = null)
    {
        var entries = new List<MarkEntry>();
        var publicMarks = new List<object>();
        if (sourceScreenRect.Width <= 0 || sourceScreenRect.Height <= 0 || bitmap.Width <= 0 || bitmap.Height <= 0)
            return (entries, []);

        var scaleX = (double)bitmap.Width / sourceScreenRect.Width;
        var scaleY = (double)bitmap.Height / sourceScreenRect.Height;
        var usedCenters = new List<(int X, int Y)>();

        using var g = Graphics.FromImage(bitmap);
        g.SmoothingMode = SmoothingMode.AntiAlias;
        g.TextRenderingHint = TextRenderingHint.AntiAliasGridFit;
        using var boxPen = new Pen(PresentationTheme.Edge, 2f);
        using var badgeBrush = new SolidBrush(PresentationTheme.LabelBottom);
        using var badgeRim = new Pen(PresentationTheme.Ice, 1.2f);
        using var textBrush = new SolidBrush(Color.White);
        using var font = new Font("Segoe UI", 11f, FontStyle.Bold, GraphicsUnit.Pixel);
        using var fmt = new StringFormat { Alignment = StringAlignment.Center, LineAlignment = StringAlignment.Center };

        foreach (var ctrl in controls)
        {
            if (entries.Count >= maxMarks) break;
            if (ctrl.Bounds.IsEmpty || ctrl.Bounds.Width < 6 || ctrl.Bounds.Height < 6) continue;
            var screenBox = Rectangle.FromLTRB(
                (int)Math.Floor(ctrl.Bounds.Left),
                (int)Math.Floor(ctrl.Bounds.Top),
                (int)Math.Ceiling(ctrl.Bounds.Right),
                (int)Math.Ceiling(ctrl.Bounds.Bottom));
            var clipped = Rectangle.Intersect(screenBox, sourceScreenRect);
            if (clipped.Width < 6 || clipped.Height < 6) continue;

            var centerX = clipped.Left + clipped.Width / 2;
            var centerY = clipped.Top + clipped.Height / 2;
            if (usedCenters.Any(pt => Math.Abs(pt.X - centerX) <= 5 && Math.Abs(pt.Y - centerY) <= 5)) continue;
            usedCenters.Add((centerX, centerY));

            var mark = entries.Count + 1;
            entries.Add(new(mark, centerX, centerY, clipped, ctrl.Ref, ctrl.Role, ctrl.Name));
            if (string.IsNullOrEmpty(ctrl.Ref))
                publicMarks.Add(new { mark, role = ctrl.Role, name = ctrl.Name, source = "ocr" });
            else if (string.IsNullOrEmpty(ctrl.Name) && hints != null && hints.TryGetValue(ctrl.Ref, out var hint) && !string.IsNullOrEmpty(hint))
                publicMarks.Add(new { mark, role = ctrl.Role, name = ctrl.Name, hint, @ref = ctrl.Ref });
            else
                publicMarks.Add(new { mark, role = ctrl.Role, name = ctrl.Name, @ref = ctrl.Ref });

            var ix = (int)Math.Round((clipped.Left - sourceScreenRect.Left) * scaleX);
            var iy = (int)Math.Round((clipped.Top - sourceScreenRect.Top) * scaleY);
            var iw = Math.Max(4, (int)Math.Round(clipped.Width * scaleX));
            var ih = Math.Max(4, (int)Math.Round(clipped.Height * scaleY));
            var rect = new Rectangle(
                Math.Clamp(ix, 1, Math.Max(1, bitmap.Width - 5)),
                Math.Clamp(iy, 1, Math.Max(1, bitmap.Height - 5)),
                Math.Min(iw, Math.Max(4, bitmap.Width - Math.Clamp(ix, 1, Math.Max(1, bitmap.Width - 5)) - 1)),
                Math.Min(ih, Math.Max(4, bitmap.Height - Math.Clamp(iy, 1, Math.Max(1, bitmap.Height - 5)) - 1)));
            g.SmoothingMode = SmoothingMode.None;
            g.DrawRectangle(boxPen, rect);

            var label = mark.ToString();
            var badgeW = label.Length > 1 ? 22 : 17;
            var badgeH = 16;
            var bx = Math.Clamp(rect.Left, 1, Math.Max(1, bitmap.Width - badgeW - 1));
            var by = Math.Clamp(rect.Top >= badgeH + 1 ? rect.Top - badgeH : rect.Top + 1, 1, Math.Max(1, bitmap.Height - badgeH - 1));
            var badge = new Rectangle(bx, by, badgeW, badgeH);
            g.SmoothingMode = SmoothingMode.AntiAlias;
            using var path = new GraphicsPath();
            path.AddRoundedRectangle(badge, new Size(4, 4));
            g.FillPath(badgeBrush, path);
            g.DrawPath(badgeRim, path);
            g.DrawString(label, font, textBrush, badge, fmt);
        }

        return (entries, publicMarks.ToArray());
    }

    private (List<MarkEntry> Entries, object[] PublicMarks) CollectAndAnnotateMarks(Bitmap bitmap, WindowEntry window, Rectangle sourceScreenRect, int maxMarks, LocalOcr.OcrScanResult? hybridOcr = null)
    {
        var collected = new List<(string Ref, string Role, string Name, System.Windows.Rect Bounds)>();
        var uiaBoxes = new List<Rectangle>();
        var hints = new Dictionary<string, string>();
        var root = AutomationElement.FromHandleBuildCache(window.Handle);
        var queue = new Queue<(AutomationElement Element, int Depth, AncestryChain? Chain)>();
        queue.Enqueue((root, 0, null));
        var walker = TreeWalker.ControlViewWalker;
        var visited = 0;
        var sw = Stopwatch.StartNew();

        while (queue.Count > 0 && visited < 700 && sw.ElapsedMilliseconds < 1200 && collected.Count < maxMarks * 2)
        {
            var (element, level, chain) = queue.Dequeue();
            try
            {
                visited++;
                var snap = element.ReadCached();
                if (snap.IsOffscreen) continue;
                var isInteractive = IsInteractive(snap.ControlType);
                if (level > 0 && isInteractive && snap.IsEnabled && !snap.BoundingRectangle.IsEmpty && snap.BoundingRectangle.Width >= 6 && snap.BoundingRectangle.Height >= 6)
                {
                    var box = Rectangle.FromLTRB((int)snap.BoundingRectangle.Left, (int)snap.BoundingRectangle.Top, (int)snap.BoundingRectangle.Right, (int)snap.BoundingRectangle.Bottom);
                    if (box.IntersectsWith(sourceScreenRect))
                    {
                        var reference = AddRef(window, element, snap, FormatChain(chain));
                        var role = snap.ControlType.ProgrammaticName.Replace("ControlType.", "").ToLowerInvariant();
                        var cleanName = Trim(snap.Name, 120);
                        if (string.IsNullOrEmpty(cleanName))
                        {
                            var fallbackHint = !string.IsNullOrWhiteSpace(snap.AutomationId) ? snap.AutomationId : element.Current.HelpText;
                            if (!string.IsNullOrWhiteSpace(fallbackHint)) hints[reference] = Trim(fallbackHint, 80);
                        }
                        collected.Add((reference, role, cleanName, snap.BoundingRectangle));
                        uiaBoxes.Add(box);
                    }
                }
                if (level >= 12) continue;
                var selfPart = $"{snap.RuntimeId}:{snap.ControlTypeId}:{snap.AutomationId}:{snap.Name}";
                var childChain = snap.NativeWindowHandle == window.Handle.ToInt64()
                    ? new AncestryChain(selfPart, null)
                    : new AncestryChain(selfPart, level == 0 && chain == null ? AncestryChainFrom(element, window) : chain);
                var child = walker.GetFirstChildCached(element);
                while (child != null && queue.Count + visited < 700 && sw.ElapsedMilliseconds < 1200)
                {
                    queue.Enqueue((child, level + 1, childChain));
                    child = walker.GetNextSiblingCached(child);
                }
            }
            catch (ElementNotAvailableException) { }
            catch (System.Runtime.InteropServices.COMException) { }
            catch (DesktopError) { }
        }

        if (hybridOcr != null)
        {
            foreach (var phrase in hybridOcr.Phrases)
            {
                if (collected.Count >= maxMarks * 2) break;
                var pb = phrase.ScreenBounds;
                if (pb.Width < 6 || pb.Height < 6) continue;
                var area = Math.Max(1, pb.Width * pb.Height);
                var coveredByUia = uiaBoxes.Any(ub =>
                {
                    if (ub.Contains(phrase.ScreenX, phrase.ScreenY)) return true;
                    var inter = Rectangle.Intersect(ub, pb);
                    return inter.Width > 0 && inter.Height > 0 && inter.Width * inter.Height >= area * 0.35;
                });
                if (!coveredByUia)
                {
                    collected.Add(("", "ocr_text", Trim(phrase.Text, 120), new System.Windows.Rect(pb.Left, pb.Top, pb.Width, pb.Height)));
                }
            }
        }

        return AnnotateBitmap(bitmap, sourceScreenRect, collected, maxMarks, hints);
    }

    private bool IsWindowCleanlyVisibleOnScreen(WindowEntry window)
    {
        if (Native.IsIconic(window.Handle) || !Native.IsWindowVisible(window.Handle) || Native.IsCloaked(window.Handle))
            return false;
        if (!Native.GetWindowRect(window.Handle, out var r) || r.Width < 40 || r.Height < 40)
            return false;
        var vis = Rectangle.Intersect(new Rectangle(r.Left, r.Top, r.Width, r.Height), System.Windows.Forms.SystemInformation.VirtualScreen);
        if (vis.Width < r.Width * 0.85 || vis.Height < r.Height * 0.85)
            return false;
        Span<(int X, int Y)> samples =
        [
            (vis.Left + vis.Width / 2, vis.Top + vis.Height / 2),
            (vis.Left + vis.Width / 4, vis.Top + vis.Height / 4),
            (vis.Left + vis.Width * 3 / 4, vis.Top + vis.Height / 4),
            (vis.Left + vis.Width / 4, vis.Top + vis.Height * 3 / 4),
            (vis.Left + vis.Width * 3 / 4, vis.Top + vis.Height * 3 / 4)
        ];
        foreach (var (sx, sy) in samples)
        {
            var hit = Native.GetAncestor(Native.WindowFromPoint(new Native.Point(sx, sy)), 2);
            if (hit != window.Handle && !ControlPresentation.OwnsWindow(hit) && hit != CursorOverlay.WindowHandle)
                return false;
        }
        return true;
    }

    private (Bitmap Crop, Rectangle VisibleScreenRect, Native.Rect WindowRect) CaptureWindowRegionInRam(WindowEntry window, string mode, ElementEntry? rootEntry, JsonElement args)
    {
        if (mode == "auto")
            mode = IsWindowCleanlyVisibleOnScreen(window) ? "screen" : "window";
        if (mode is not ("window" or "screen")) throw new DesktopError("INVALID_ARGUMENT", "OCR mode must be auto, window or screen.");
        if (mode == "screen" && !IsWindowCleanlyVisibleOnScreen(window)) EnsureForeground(window);
        if (Native.IsIconic(window.Handle) || !Native.GetWindowRect(window.Handle, out var rect) || rect.Width <= 0 || rect.Height <= 0)
            throw new DesktopError("WINDOW_MINIMIZED", "Window is minimized or has no capture area.");

        var frameRect = mode == "window" ? WindowCapture.Bounds(window.Handle) : rect;
        var visible = new Rectangle(frameRect.Left, frameRect.Top, frameRect.Width, frameRect.Height);
        if (mode == "screen") visible = Rectangle.Intersect(visible, System.Windows.Forms.SystemInformation.VirtualScreen);
        if (visible.Width <= 0 || visible.Height <= 0) throw new DesktopError("CAPTURE_UNAVAILABLE", "Window is outside the visible desktop.");
        if ((long)visible.Width * visible.Height > 16000000) throw new DesktopError("CAPTURE_TOO_LARGE", "Choose a smaller window or region.");

        using var raw = mode == "window" ? WindowCapture.Capture(window.Handle) : new Bitmap(visible.Width, visible.Height, PixelFormat.Format32bppArgb);
        if (mode == "screen") { using var graphics = Graphics.FromImage(raw); graphics.CopyFromScreen(visible.Location, Point.Empty, visible.Size); }
        else visible.Size = raw.Size;

        var fullSource = visible;
        if (rootEntry != null)
        {
            var rb = rootEntry.Element.Current.BoundingRectangle;
            if (rb.IsEmpty || rb.Width < 2 || rb.Height < 2) throw new DesktopError("NOT_ACTIONABLE", "root_ref has no visible bounding rectangle.");
            var rCrop = Rectangle.Intersect(visible, Rectangle.FromLTRB((int)Math.Floor(rb.Left), (int)Math.Floor(rb.Top), (int)Math.Ceiling(rb.Right), (int)Math.Ceiling(rb.Bottom)));
            if (rCrop.Width < 2 || rCrop.Height < 2) throw new DesktopError("CAPTURE_UNAVAILABLE", "root_ref is outside the captured window rectangle.");
            visible = rCrop;
        }
        else if (args.TryGetProperty("region", out var region))
        {
            var x = region.Number("x", 0, 0, 32768);
            var y = region.Number("y", 0, 0, 32768);
            var width = region.Number("width", 0, 1, 8192);
            var height = region.Number("height", 0, 1, 8192);
            var crop = new Rectangle(rect.Left + x, rect.Top + y, width, height);
            if (!visible.Contains(crop)) throw new DesktopError("INVALID_ARGUMENT", "OCR region must be inside the visible window rectangle.");
            visible = crop;
        }

        var cropped = raw.Clone(new Rectangle(visible.X - fullSource.X, visible.Y - fullSource.Y, visible.Width, visible.Height), PixelFormat.Format32bppArgb);
        return (cropped, visible, rect);
    }

    private void ClickMark(JsonElement args, WindowEntry window)
    {
        var captureId = args.Text("capture_id") ?? throw new DesktopError("INVALID_ARGUMENT", "capture_id is required for click_mark.");
        var markNum = args.Number("mark", -1, 1, 200);
        if (!captures.TryGetValue(captureId, out var capture) || capture.Window != null && capture.Window.Id != window.Id || DateTime.UtcNow - capture.Created > TimeSpan.FromSeconds(10))
            throw new DesktopError("STALE_CAPTURE", "Capture is missing, expired, used, or belongs to another window. Capture again.");
        if (capture.Marks == null || capture.Marks.Count == 0)
            throw new DesktopError("INVALID_ARGUMENT", "Capture has no Set-of-Marks annotations. Call desktop_capture with annotate=true or desktop_read with operation=ocr.");
        EnsureForeground(window);
        if (!Native.GetWindowRect(window.Handle, out var current)) throw new DesktopError("WINDOW_CHANGED", "Window geometry is unavailable.");
        if (!windowGeometry.TryGetValue(captureId, out var original) || !SameRect(current, original))
            throw new DesktopError("WINDOW_CHANGED", "Window moved or resized after capture. Capture again.");
        var mark = capture.Marks.FirstOrDefault(m => m.Mark == markNum) ?? throw new DesktopError("INVALID_ARGUMENT", $"Mark {markNum} does not exist in this capture.");
        var button = args.Text("button") ?? "left";
        var count = args.Number("count", 1, 1, 3);
        if (button is not ("left" or "right" or "middle")) throw new DesktopError("INVALID_ARGUMENT", "Invalid mouse button.");
        var point = new Native.Point(mark.ScreenX, mark.ScreenY);
        CheckPoint(window, point, true);
        var caption = PresentationTheme.ActionCaption("đang bấm", string.IsNullOrWhiteSpace(mark.Name) ? $"#{mark.Mark}" : mark.Name);
        CursorOverlay.Highlight(new System.Windows.Rect(mark.ScreenBounds.Left, mark.ScreenBounds.Top, mark.ScreenBounds.Width, mark.ScreenBounds.Height), false, true, true, caption);
        if (CursorOverlay.WaitBeforeAction())
        {
            if (!Native.GetWindowRect(window.Handle, out var afterGlide) || !SameRect(afterGlide, original))
                throw new DesktopError("WINDOW_CHANGED", "Window moved or resized before click_mark completed. Capture again.");
            CheckPoint(window, point, true);
        }
        ConsumeCapture(captureId);
        Native.WithPointerModifiers(args, () => Native.ClickAt(point.X, point.Y, button, count));
    }

    private void ClickOcr(JsonElement args, WindowEntry window)
    {
        var query = args.Text("text", 10000);
        if (string.IsNullOrWhiteSpace(query)) throw new DesktopError("INVALID_ARGUMENT", "click_ocr requires non-empty text.");
        var exact = args.Flag("exact", true);
        var hasIndex = args.TryGetProperty("index", out _);
        var requestedIndex = args.Number("index", 0, 0, 199);
        var button = args.Text("button") ?? "left";
        var count = args.Number("count", 1, 1, 3);
        if (button is not ("left" or "right" or "middle")) throw new DesktopError("INVALID_ARGUMENT", "Invalid mouse button.");

        EnsureForeground(window);
        if (!Native.GetWindowRect(window.Handle, out var beforeRect))
            throw new DesktopError("WINDOW_CHANGED", "Window geometry is unavailable.");

        LocalOcr.OcrScanResult scan;
        Native.Rect baselineRect = beforeRect;
        var captureId = args.Text("capture_id");
        if (captureId != null)
        {
            if (!captures.TryGetValue(captureId, out var cached) || cached.Window?.Id != window.Id || DateTime.UtcNow - cached.Created > TimeSpan.FromSeconds(10) || cached.OcrScan == null)
                throw new DesktopError("STALE_CAPTURE", "OCR capture_id is missing, expired, consumed, or has no OCR scan.");
            if (!windowGeometry.TryGetValue(captureId, out baselineRect) || !SameRect(beforeRect, baselineRect))
                throw new DesktopError("WINDOW_CHANGED", "Window moved or resized after OCR read. Read OCR again.");
            scan = cached.OcrScan;
        }
        else
        {
            var clickOcrMode = args.Text("mode") ?? "auto";
            var (crop, visible, winRect) = CaptureWindowRegionInRam(window, clickOcrMode, null, args);
            try
            {
                scan = LocalOcr.RecognizeBitmap(crop, visible, args.Text("language", 40), args.Number("timeout_ms", 3500, 200, 5000));
                baselineRect = winRect;
            }
            finally { crop.Dispose(); }
        }

        var matches = LocalOcr.MatchTargets(scan, query, exact);
        if (matches.Length == 0)
        {
            var topSegments = scan.Phrases.Take(10).Select(p => new
            {
                text = Trim(p.Text, 120),
                bounds = new { x = p.ScreenBounds.Left - baselineRect.Left, y = p.ScreenBounds.Top - baselineRect.Top, width = p.ScreenBounds.Width, height = p.ScreenBounds.Height }
            }).ToArray();
            throw new DesktopError("OCR_TARGET_NOT_FOUND", $"No OCR text matched '{Trim(query, 80)}' in this window.", new
            {
                delivery = "not_sent",
                query = Trim(query, 120),
                exact,
                language = scan.Language,
                candidates = topSegments
            });
        }

        LocalOcr.OcrTargetMatch chosen;
        if (hasIndex)
        {
            if (requestedIndex < 0 || requestedIndex >= matches.Length)
                throw new DesktopError("INVALID_ARGUMENT", $"OCR match index {requestedIndex} is out of range (0..{matches.Length - 1}).", new { delivery = "not_sent", match_count = matches.Length });
            chosen = matches[requestedIndex];
        }
        else if (matches.Length > 1)
        {
            var cands = matches.Take(8).Select(m => new
            {
                index = m.Index,
                text = Trim(m.Text, 120),
                bounds = new { x = m.ScreenBounds.Left - baselineRect.Left, y = m.ScreenBounds.Top - baselineRect.Top, width = m.ScreenBounds.Width, height = m.ScreenBounds.Height }
            }).ToArray();
            throw new DesktopError("AMBIGUOUS_OCR_TARGET", $"Multiple OCR text regions ({matches.Length}) matched '{Trim(query, 80)}'. Pass index (0..{matches.Length - 1}) or a more specific text/region.", new
            {
                delivery = "not_sent",
                match_count = matches.Length,
                candidates = cands
            });
        }
        else
        {
            chosen = matches[0];
        }

        var point = new Native.Point(chosen.ScreenX, chosen.ScreenY);
        CheckPoint(window, point, true);
        var caption = PresentationTheme.ActionCaption("đang bấm", chosen.Text);
        CursorOverlay.Highlight(new System.Windows.Rect(chosen.ScreenBounds.Left, chosen.ScreenBounds.Top, chosen.ScreenBounds.Width, chosen.ScreenBounds.Height), false, true, true, caption);
        if (CursorOverlay.WaitBeforeAction())
        {
            if (!Native.GetWindowRect(window.Handle, out var afterGlide) || !SameRect(afterGlide, baselineRect))
                throw new DesktopError("WINDOW_CHANGED", "Window moved or resized before click_ocr completed.");
            CheckPoint(window, point, true);
        }
        if (captureId != null) ConsumeCapture(captureId);
        Native.WithPointerModifiers(args, () => Native.ClickAt(point.X, point.Y, button, count));
    }

    private static object InternalBrowserOcr(JsonElement args)
    {
        if (args.ValueKind != JsonValueKind.Object) throw new DesktopError("INVALID_ARGUMENT", "Invalid internal OCR request.");
        var base64 = args.Text("png_base64", 24_000_000) ?? throw new DesktopError("INVALID_ARGUMENT", "png_base64 is required.");
        byte[] bytes;
        try { bytes = Convert.FromBase64String(base64); }
        catch (FormatException) { throw new DesktopError("INVALID_ARGUMENT", "Invalid base64 PNG payload."); }
        var scan = LocalOcr.RecognizePngBytes(bytes, args.Text("language", 40), args.Number("timeout_ms", 4000, 200, 8000));
        return new
        {
            text = scan.Text,
            language = scan.Language,
            available_languages = scan.AvailableLanguages,
            scale = Math.Round(scan.Scale, 2),
            line_count = scan.RowCount,
            word_count = scan.Words.Length,
            elapsed_ms = scan.ElapsedMs,
            phrases = scan.Phrases.Select(p => new
            {
                index = p.Index,
                text = p.Text,
                x = p.ScreenX,
                y = p.ScreenY,
                bounds = new { x = p.ScreenBounds.Left, y = p.ScreenBounds.Top, width = p.ScreenBounds.Width, height = p.ScreenBounds.Height }
            }).ToArray()
        };
    }
}
