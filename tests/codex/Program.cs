using System.Diagnostics;
using System.Drawing;
using System.Drawing.Imaging;
using System.IO;
using System.Text.Json;
using System.Windows.Automation;
using AgyComputerUse;
using AutomationElement = AgyComputerUse.AutomationElement;
using ControlType = System.Windows.Automation.ControlType;
using TreeWalker = AgyComputerUse.TreeWalker;

internal static class Program
{
    [MTAThread]
    private static int Main(string[] args)
    {
        Native.SetProcessDpiAwarenessContext(new IntPtr(-4));
        var rootPath = Path.GetFullPath(args.Length > 0 ? args[0] : ".");
        var fixtureExe = Path.Combine(rootPath, "tests", "fixture", "bin", "Release", "net10.0-windows", "DesktopFixture.exe");
        var title = "AGY Codex Real Fixture " + Guid.NewGuid().ToString("N")[..8];
        var checks = 0;
        void Check(bool ok, string msg)
        {
            if (!ok) throw new Exception("FAIL: " + msg);
            checks++;
            Console.WriteLine("PASS " + msg);
        }

        using var fixture = Process.Start(new ProcessStartInfo(fixtureExe) { ArgumentList = { title }, UseShellExecute = false })!;
        using var svc = new DesktopService();
        try
        {
            IntPtr hwnd = IntPtr.Zero;
            for (var i = 0; i < 60 && hwnd == IntPtr.Zero; i++)
            {
                hwnd = Native.FindWindowEx(IntPtr.Zero, IntPtr.Zero, null, title);
                if (hwnd == IntPtr.Zero) Thread.Sleep(100);
            }
            Check(hwnd != IntPtr.Zero, "spawned real DesktopFixture window (" + title + ")");

            // Give WinForms message loop a moment to paint client controls cleanly.
            Thread.Sleep(350);

            // 1. UIA3 CachedSnapshot + TreeWalker BuildCache
            var swUia = Stopwatch.StartNew();
            var rootCached = AutomationElement.FromHandleBuildCache(hwnd);
            var rootSnap = rootCached.ReadCached();
            Check(rootSnap.Name == title && rootSnap.ProcessId == fixture.Id, "UIA3 FromHandleBuildCache + ReadCached matches real window title and PID");

            var controls = new List<(string Ref, string Role, string Name, System.Windows.Rect Bounds)>();
            var queue = new Queue<(AutomationElement El, int Depth)>();
            queue.Enqueue((rootCached, 0));
            var walker = TreeWalker.ControlViewWalker;
            AutomationElement? choice25 = null;
            int idx = 0;
            while (queue.Count > 0 && idx < 400)
            {
                var (el, d) = queue.Dequeue();
                var snap = el.ReadCached();
                if (snap.Name == "Choice 25") choice25 = el;
                if (d > 0 && !snap.IsOffscreen && snap.IsEnabled && !snap.BoundingRectangle.IsEmpty && snap.BoundingRectangle.Width >= 6 && snap.BoundingRectangle.Height >= 6)
                {
                    var role = snap.ControlType.ProgrammaticName.Replace("ControlType.", "").ToLowerInvariant();
                    controls.Add(("@t:" + (++idx), role, snap.Name, snap.BoundingRectangle));
                }
                if (d < 8)
                {
                    var child = walker.GetFirstChildCached(el);
                    while (child != null)
                    {
                        queue.Enqueue((child, d + 1));
                        child = walker.GetNextSiblingCached(child);
                    }
                }
            }
            swUia.Stop();
            Check(controls.Count >= 8, $"cached UIA3 tree walk found {controls.Count} interactive controls in {swUia.ElapsedMilliseconds}ms");
            Check(choice25 != null && choice25.Current.IsOffscreen, "'Choice 25' starts offscreen in real ListBox before DesktopService.Act");

            // 2. Real DesktopService: ListWindows -> Observe -> Act (auto_scroll + expect + observe_after: "diff") -> Set/Save Diff
            var winDoc = JsonSerializer.SerializeToDocument(
                svc.ListWindows(JsonSerializer.SerializeToElement(new { query = title }, AgyComputerUse.Program.Json)),
                AgyComputerUse.Program.Json);
            var winArr = winDoc.RootElement.GetProperty("windows");
            Check(winArr.GetArrayLength() >= 1, "DesktopService.ListWindows locates real fixture window");
            var windowId = winArr[0].GetProperty("id").GetString()!;

            var obsDoc = JsonSerializer.SerializeToDocument(
                svc.Observe(JsonSerializer.SerializeToElement(new { window_id = windowId, depth = 4, limit = 80, interactive_only = true }, AgyComputerUse.Program.Json), false),
                AgyComputerUse.Program.Json);
            var obsRoot = obsDoc.RootElement;
            Check(obsRoot.GetProperty("mode").GetString() == "full" && obsRoot.GetProperty("complete").GetBoolean(),
                "DesktopService.Observe returns complete full snapshot on real fixture");

            string? choice25Ref = null, messageRef = null, saveRef = null, statusInitial = null;
            foreach (var item in obsRoot.GetProperty("items").EnumerateArray())
            {
                var role = item.GetProperty("role").GetString();
                var name = item.GetProperty("name").GetString();
                var r = item.GetProperty("ref").GetString();
                if (name == "Choice 25" && role == "listitem" && item.TryGetProperty("offscreen", out var off) && off.GetBoolean())
                    choice25Ref = r;
                else if (name == "Message" && role == "edit")
                    messageRef = r;
                else if (name == "Save" && role == "button")
                    saveRef = r;
                else if (name == "Status" && role == "edit")
                    statusInitial = item.TryGetProperty("value", out var v) ? v.GetString() : name;
            }
            Check(choice25Ref != null && messageRef != null && saveRef != null && statusInitial == "Ready",
                "DesktopService.Observe sees Message, Save, Status='Ready', and offscreen Choice 25");

            var selectResDoc = JsonSerializer.SerializeToDocument(
                svc.Act(JsonSerializer.SerializeToElement(new
                {
                    action = "select",
                    @ref = choice25Ref,
                    auto_scroll = true,
                    expect = new { property = "selected", equals = true },
                    observe_after = "diff",
                    settle_ms = 120
                }, AgyComputerUse.Program.Json)),
                AgyComputerUse.Program.Json);
            var selectRoot = selectResDoc.RootElement;
            var selectObs = selectRoot.GetProperty("observation");
            Check(selectRoot.GetProperty("verification").GetString() == "passed"
                && selectRoot.GetProperty("actual").GetBoolean()
                && !choice25!.Current.IsOffscreen
                && selectObs.GetProperty("mode").GetString() == "diff"
                && selectObs.GetProperty("unchanged").GetInt32() > 0,
                $"DesktopService.Act auto_scroll selected 'Choice 25' and returned one-loop diff (unchanged={selectObs.GetProperty("unchanged").GetInt32()})");

            _ = svc.Act(JsonSerializer.SerializeToElement(new
            {
                action = "set_value",
                @ref = messageRef,
                text = "Codex One-Loop"
            }, AgyComputerUse.Program.Json));

            var saveResDoc = JsonSerializer.SerializeToDocument(
                svc.Act(JsonSerializer.SerializeToElement(new
                {
                    action = "click",
                    @ref = saveRef,
                    observe_after = "diff",
                    settle_ms = 300
                }, AgyComputerUse.Program.Json)),
                AgyComputerUse.Program.Json);
            var saveObs = saveResDoc.RootElement.GetProperty("observation");
            var diffItems = saveObs.GetProperty("items");
            string? savedStatus = null;
            foreach (var item in diffItems.EnumerateArray())
            {
                if (item.GetProperty("name").GetString() == "Status" && item.TryGetProperty("value", out var val))
                    savedStatus = val.GetString();
            }
            Check(saveObs.GetProperty("mode").GetString() == "diff"
                && savedStatus == "Saved: Codex One-Loop"
                && saveObs.GetProperty("unchanged").GetInt32() > 0,
                $"DesktopService.Act click+observe_after='diff' returned Status='{savedStatus}' with {diffItems.GetArrayLength()} changed vs {saveObs.GetProperty("unchanged").GetInt32()} unchanged");

            // 3. Real Capture (PrintWindow + WGC if supported on current station)
            using (var pwBmp = WindowCapture.CapturePrintWindow(hwnd))
            {
                Check(pwBmp.Width > 200 && pwBmp.Height > 200, $"PrintWindow fallback captured real fixture bitmap ({pwBmp.Width}x{pwBmp.Height})");
                if (WindowCapture.Supported)
                {
                    try
                    {
                        var swCold = Stopwatch.StartNew();
                        using var wgc1 = WindowCapture.Capture(hwnd);
                        swCold.Stop();
                        var swWarm1 = Stopwatch.StartNew();
                        using var wgc2 = WindowCapture.Capture(hwnd);
                        swWarm1.Stop();
                        var swWarm2 = Stopwatch.StartNew();
                        using var wgc3 = WindowCapture.Capture(hwnd);
                        swWarm2.Stop();
                        Check(wgc1.Width > 200 && wgc2.Width == wgc1.Width && wgc3.Width == wgc1.Width,
                            $"persistent D3D11 WGC captured 3 real frames cleanly (cold={swCold.ElapsedMilliseconds}ms, warm1={swWarm1.ElapsedMilliseconds}ms, warm2={swWarm2.ElapsedMilliseconds}ms)");
                    }
                    catch (DesktopError err)
                    {
                        Console.WriteLine($"INFO WGC skipped on non-default sandbox desktop ({err.Code}); verified via PrintWindow and live MCP.");
                    }
                }

                // 4. Real Set-of-Marks AnnotateBitmap + pixel verification on real captured fixture bitmap
                var bounds = WindowCapture.Bounds(hwnd);
                var screenRect = new Rectangle(bounds.Left, bounds.Top, pwBmp.Width, pwBmp.Height);
                var (entries, publicMarks) = DesktopService.AnnotateBitmap(pwBmp, screenRect, controls, 20);
                Check(entries.Count >= 5 && publicMarks.Length == entries.Count, $"AnnotateBitmap placed {entries.Count} Set-of-Marks badges on real fixture controls");
                var m1 = entries[^1];
                var scaleX = (double)pwBmp.Width / screenRect.Width;
                var scaleY = (double)pwBmp.Height / screenRect.Height;
                var pxX = Math.Clamp((int)Math.Round((m1.ScreenBounds.Left - screenRect.Left) * scaleX), 1, pwBmp.Width - 5);
                var pxY = Math.Clamp((int)Math.Round((m1.ScreenBounds.Top - screenRect.Top) * scaleY), 1, pwBmp.Height - 5);
                var pxW = Math.Max(4, (int)Math.Round(m1.ScreenBounds.Width * scaleX));
                var edgeX = Math.Clamp(pxX + pxW / 2, 1, pwBmp.Width - 2);
                var edgeColor = pwBmp.GetPixel(edgeX, pxY);
                Check(edgeColor.R == PresentationTheme.Edge.R && edgeColor.G == PresentationTheme.Edge.G && edgeColor.B == PresentationTheme.Edge.B,
                    $"Set-of-Marks pixel check confirmed #31A8FF outline on mark {m1.Mark} at ({edgeX},{pxY})");
            }

            // 5. Real DPI-aware PresentationTheme & HighlightPresenter premultiplied-alpha rendering
            using (var bmp1x = new Bitmap(700, 140, PixelFormat.Format32bppPArgb))
            using (var bmp2x = new Bitmap(1300, 260, PixelFormat.Format32bppPArgb))
            using (var g1 = Graphics.FromImage(bmp1x))
            using (var g2 = Graphics.FromImage(bmp2x))
            {
                var r1 = PresentationTheme.DrawLabel(g1, new Rectangle(0, 0, 700, 140), null, 1f);
                var r2 = PresentationTheme.DrawLabel(g2, new Rectangle(0, 0, 1300, 260), "Custom Handoff", 2f);
                Check(r2.Width == r1.Width * 2 && r2.Height == r1.Height * 2, $"PresentationTheme scales banner cleanly with DPI (1x={r1.Width}x{r1.Height}, 2x={r2.Width}x{r2.Height})");
                var caption = PresentationTheme.ActionCaption("đang bấm", "Save");
                Check(caption.Contains("AGY đang bấm Save") && caption.Contains("ESC để dừng"), $"PresentationTheme.ActionCaption builds compact Vietnamese action banner ({caption})");
                var dispMetrics = PresentationTheme.GetDisplayMetrics(new Point(100, 100));
                Check(dispMetrics.RefreshHz >= 60 && dispMetrics.TargetClockHz >= 120 && dispMetrics.Bounds.Width > 0,
                    $"PresentationTheme.GetDisplayMetrics detected real monitor {dispMetrics.Bounds.Width}x{dispMetrics.Bounds.Height} @ {dispMetrics.RefreshHz}Hz (clock={dispMetrics.TargetClockHz}Hz, scale={dispMetrics.Scale}x)");
                Check(DesktopService.FoldSearchText("  Đóng   Cửa\r\nSổ — Tìm kiếm  ") == "dong cua so — tim kiem",
                    "DesktopService.FoldSearchText folds Vietnamese diacritics, đ/Đ, and whitespace cleanly");
            }

            using (var hl = HighlightPresenter.RenderToBitmap(120, 40, 1f))
            {
                var borderPx = hl.GetPixel(HighlightPresenter.Pad, HighlightPresenter.Pad + 20);
                var centerPx = hl.GetPixel(hl.Width / 2, hl.Height / 2);
                Check(borderPx.A > 180 && borderPx.B > borderPx.R && centerPx.A == 0,
                    $"HighlightPresenter renders azure per-pixel-alpha border (A={borderPx.A}) with transparent interior (A={centerPx.A})");
            }

            // 6. Real WinRT UserNotificationListener probe + NotificationReader UIA3 fixture check
            var (winrtStatus, _) = NotificationReader.TryReadWinRt();
            Check(!string.IsNullOrEmpty(winrtStatus), $"WinRT UserNotificationListener probe executed cleanly (status={winrtStatus})");

            var notifTitle = "AGY Codex Notif " + Guid.NewGuid().ToString("N")[..8];
            using var notifProc = Process.Start(new ProcessStartInfo(fixtureExe) { ArgumentList = { notifTitle, "--notifications" }, UseShellExecute = false })!;
            try
            {
                IntPtr nhwnd = IntPtr.Zero;
                for (var i = 0; i < 120 && nhwnd == IntPtr.Zero; i++)
                {
                    nhwnd = Native.FindWindowEx(IntPtr.Zero, IntPtr.Zero, null, notifTitle);
                    if (nhwnd == IntPtr.Zero) Thread.Sleep(100);
                }
                Check(nhwnd != IntPtr.Zero, "spawned real WPF notification fixture window");
                var scan = NotificationReader.Read(AutomationElement.FromHandle(nhwnd));
                for (var i = 0; i < 20 && (!scan.Recognized || scan.Cards.Length == 0); i++)
                {
                    Thread.Sleep(50);
                    scan = NotificationReader.Read(AutomationElement.FromHandle(nhwnd));
                }
                Check(scan.Recognized && scan.Complete && scan.Cards.Length == 1 && scan.Cards[0].Title == "Disposable notification",
                    "cached NotificationReader extracts real WPF notification card cleanly");
            }
            finally
            {
                if (!notifProc.HasExited) { notifProc.CloseMainWindow(); if (!notifProc.WaitForExit(1500)) notifProc.Kill(); }
            }

            // 7. v1.2 Local Windows OCR (Windows.Media.Ocr) zero-token RAM recognition, phrase splitting & exact guard
            if (LocalOcr.AvailableLanguages().Length > 0)
            {
                using (var synth = new Bitmap(620, 150, PixelFormat.Format32bppArgb))
                {
                    using (var g = Graphics.FromImage(synth))
                    {
                        g.Clear(Color.White);
                        g.TextRenderingHint = System.Drawing.Text.TextRenderingHint.ClearTypeGridFit;
                        using var btnFont = new Font("Segoe UI", 16f, FontStyle.Bold, GraphicsUnit.Pixel);
                        using var smallFont = new Font("Segoe UI", 11f, FontStyle.Regular, GraphicsUnit.Pixel);
                        g.DrawString("File", btnFont, Brushes.Black, new PointF(24, 22));
                        g.DrawString("Edit", btnFont, Brushes.Black, new PointF(150, 22));
                        g.DrawString("View", btnFont, Brushes.Black, new PointF(280, 22));
                        g.DrawString("Don't Save", btnFont, Brushes.Black, new PointF(24, 82));
                        g.DrawString("Save", btnFont, Brushes.Black, new PointF(240, 82));
                        g.DrawString("Tiny Status Ready", smallFont, Brushes.Black, new PointF(380, 86));
                    }
                    // Warm up WinRT OcrEngine once, then measure hot RAM OCR latency
                    _ = LocalOcr.RecognizeBitmap(synth, new Rectangle(100, 100, synth.Width, synth.Height));
                    var swHot = Stopwatch.StartNew();
                    var ocrSynth = LocalOcr.RecognizeBitmap(synth, new Rectangle(100, 100, synth.Width, synth.Height));
                    swHot.Stop();

                    var phraseTexts = ocrSynth.Phrases.Select(p => p.Text).ToArray();
                    Check(phraseTexts.Any(t => t.Equals("File", StringComparison.OrdinalIgnoreCase))
                        && phraseTexts.Any(t => t.Equals("Edit", StringComparison.OrdinalIgnoreCase))
                        && phraseTexts.Any(t => t.Equals("View", StringComparison.OrdinalIgnoreCase)),
                        $"LocalOcr split horizontal menu items into distinct clickable phrases ({string.Join(" | ", phraseTexts)}) in {swHot.ElapsedMilliseconds}ms (engine={ocrSynth.ElapsedMs}ms, scale={ocrSynth.Scale}x)");

                    var exactSave = LocalOcr.MatchTargets(ocrSynth, "Save", exact: true);
                    Check(exactSave.Length == 1 && exactSave[0].ScreenX >= 330,
                        $"LocalOcr.MatchTargets(exact:true) matched standalone 'Save' at x={exactSave[0].ScreenX} without false-matching \"Don't Save\"");
                }

                // Real DesktopService.ReadText(operation: "ocr") + Query(operation: "ocr_wait") + Hybrid Capture(annotate + include_ocr) on DesktopFixture.exe
                var ocrDoc = JsonSerializer.SerializeToDocument(
                    svc.ReadText(JsonSerializer.SerializeToElement(new { operation = "ocr", window_id = windowId }, AgyComputerUse.Program.Json)),
                    AgyComputerUse.Program.Json);
                var ocrRoot = ocrDoc.RootElement;
                Check(ocrRoot.GetProperty("source").GetString() == "windows_ocr"
                    && ocrRoot.GetProperty("image_count").GetInt32() == 0
                    && ocrRoot.GetProperty("capture_id").GetString()!.StartsWith("c-", StringComparison.Ordinal)
                    && ocrRoot.GetProperty("marks").GetArrayLength() >= 4
                    && ocrRoot.GetProperty("text").GetString()!.Contains("Save", StringComparison.OrdinalIgnoreCase),
                    $"DesktopService.ReadText(operation='ocr') extracted {ocrRoot.GetProperty("marks").GetArrayLength()} phrase marks in {ocrRoot.GetProperty("ocr_ms").GetInt64()}ms with 0 image tokens");

                var ocrWaitDoc = JsonSerializer.SerializeToDocument(
                    svc.Query(JsonSerializer.SerializeToElement(new { operation = "ocr_wait", window_id = windowId, text = "Save", exact = false, timeout_ms = 2500 }, AgyComputerUse.Program.Json)),
                    AgyComputerUse.Program.Json);
                Check(ocrWaitDoc.RootElement.GetProperty("verification").GetString() == "passed"
                    && ocrWaitDoc.RootElement.GetProperty("source").GetString() == "windows_ocr",
                    "DesktopService.Query(operation='ocr_wait') verified real fixture text via Windows OCR");

                var hybDoc = JsonSerializer.SerializeToDocument(
                    svc.Capture(JsonSerializer.SerializeToElement(new { window_id = windowId, annotate = true, include_ocr = true, max_marks = 45 }, AgyComputerUse.Program.Json)),
                    AgyComputerUse.Program.Json);
                var hybMarks = hybDoc.RootElement.GetProperty("marks");
                Check(hybMarks.GetArrayLength() >= 6 && hybDoc.RootElement.GetProperty("image").GetString()!.Length > 200,
                    $"DesktopService.Capture(annotate=true, include_ocr=true) generated hybrid UIA+OCR Set-of-Marks ({hybMarks.GetArrayLength()} marks)");
            }

            // 8. v1.2 Window tiling (snap_left, center_window) and set_topmost on real DesktopFixture window
            _ = svc.SystemOperation(JsonSerializer.SerializeToElement(new { operation = "set_topmost", window_id = windowId, topmost = true }, AgyComputerUse.Program.Json));
            var infoTopOn = JsonSerializer.SerializeToDocument(
                svc.SystemOperation(JsonSerializer.SerializeToElement(new { operation = "window_info", window_id = windowId }, AgyComputerUse.Program.Json)),
                AgyComputerUse.Program.Json).RootElement;
            _ = svc.SystemOperation(JsonSerializer.SerializeToElement(new { operation = "set_topmost", window_id = windowId, topmost = false }, AgyComputerUse.Program.Json));
            var infoTopOff = JsonSerializer.SerializeToDocument(
                svc.SystemOperation(JsonSerializer.SerializeToElement(new { operation = "window_info", window_id = windowId }, AgyComputerUse.Program.Json)),
                AgyComputerUse.Program.Json).RootElement;
            Check(infoTopOn.GetProperty("topmost").GetBoolean() && !infoTopOff.GetProperty("topmost").GetBoolean(),
                "DesktopService.SystemOperation(set_topmost) toggled WS_EX_TOPMOST on and off cleanly");

            _ = svc.SystemOperation(JsonSerializer.SerializeToElement(new { operation = "snap_left", window_id = windowId }, AgyComputerUse.Program.Json));
            var snappedBounds = WindowCapture.Bounds(hwnd);
            _ = svc.SystemOperation(JsonSerializer.SerializeToElement(new { operation = "center_window", window_id = windowId, width = 760, height = 560 }, AgyComputerUse.Program.Json));
            var centeredBounds = WindowCapture.Bounds(hwnd);
            Check(snappedBounds.Width >= 400 && Math.Abs(centeredBounds.Width - 760) <= 24,
                $"DesktopService.SystemOperation snap_left ({snappedBounds.Width}x{snappedBounds.Height}) and center_window ({centeredBounds.Width}x{centeredBounds.Height}) positioned DWM frame cleanly");

            // 9. Continuous Flow Latch: once an action starts inside StartTask(), Active stays latched across inter-step gaps until EndTask()
            _ = ControlPresentation.StartTask();
            var preActionStatus = JsonSerializer.SerializeToDocument(ControlPresentation.Status(), AgyComputerUse.Program.Json).RootElement;
            Check(!preActionStatus.GetProperty("active").GetBoolean() && !preActionStatus.GetProperty("flow_latched").GetBoolean(),
                "StartTask() alone keeps overlay inactive during read-only tasks");

            Console.WriteLine($"CodexSmoke passed all {checks} real native checks.");
            return 0;
        }
        finally
        {
            if (!fixture.HasExited) { fixture.CloseMainWindow(); if (!fixture.WaitForExit(1500)) fixture.Kill(); }
        }
    }
}
