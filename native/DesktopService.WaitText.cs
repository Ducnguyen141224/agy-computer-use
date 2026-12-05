using System.Diagnostics;
using System.Text.Json;

namespace AgyComputerUse;

internal sealed partial class DesktopService
{
    private object WaitText(JsonElement args)
    {
        var source = args.Text("source") ?? "uia";
        if (source == "ocr") return WaitOcrText(args);

        var timeout = args.Number("timeout_ms", 3000, 0, 30000);
        var clock = Stopwatch.StartNew();
        JsonElement found;
        var requested = args.TryGetProperty("count", out var count) ? count.GetInt32() : (int?)null;
        var present = args.Flag("present", true);
        do
        {
            var remaining = Math.Max(200, timeout - (int)clock.ElapsedMilliseconds);
            found = JsonSerializer.SerializeToElement(Observe(JsonSerializer.SerializeToElement(new
            {
                window_id = args.Text("window_id"), root_ref = args.Text("root_ref"), text = args.Text("text"),
                text_any = true, exact = args.Flag("exact"), interactive_only = false, limit = 80,
                depth = args.Number("depth", 12, 1, 50), budget_ms = Math.Min(args.Number("budget_ms", 1000, 200, 5000), remaining)
            }, Program.Json), true), Program.Json);
            var actual = found.GetProperty("items").GetArrayLength();
            var complete = found.GetProperty("complete").GetBoolean();
            var matched = requested.HasValue ? complete && actual == requested.Value : present ? actual > 0 : complete && actual == 0;
            if (matched) return new { verification = "passed", source = "uia", count = actual, complete, items = found.GetProperty("items"), elapsed_ms = clock.ElapsedMilliseconds };

            if (source == "auto" && actual == 0 && args.Text("window_id") != null && args.Text("root_ref") == null)
            {
                var ocrTry = TryPollOcrOnce(args, Math.Max(250, timeout - (int)clock.ElapsedMilliseconds));
                if (ocrTry.Matched) return ocrTry.Payload!;
            }

            if (clock.ElapsedMilliseconds >= timeout) break;
            ControlPresentation.Delay(60);
        } while (true);
        return new { verification = "failed", source = "uia", count = found.GetProperty("items").GetArrayLength(), complete = found.GetProperty("complete"), items = found.GetProperty("items"), elapsed_ms = clock.ElapsedMilliseconds, reason = "Text condition was not proved within the bounded UIA scope. Partial reads cannot prove absence or an exact count." };
    }

    private (bool Matched, object? Payload, int LastCount, string? LastLang) TryPollOcrOnce(JsonElement args, int budgetMs, long? totalElapsedMs = null)
    {
        var rootEntry = args.Text("root_ref") is string rr ? Resolve(rr) : null;
        var window = GetWindow(args.Text("window_id") ?? rootEntry?.Window.Id);
        var query = args.Text("text", 500) ?? throw new DesktopError("INVALID_ARGUMENT", "text is required.");
        var exact = args.Flag("exact");
        var requested = args.TryGetProperty("count", out var cnt) ? cnt.GetInt32() : (int?)null;
        var present = args.Flag("present", true);

        var pollMode = args.Text("mode") ?? "auto";
        var (crop, visible, winRect) = CaptureWindowRegionInRam(window, pollMode, rootEntry, args);
        LocalOcr.OcrScanResult scan;
        try
        {
            scan = LocalOcr.RecognizeBitmap(crop, visible, args.Text("language", 40), budgetMs);
        }
        finally { crop.Dispose(); }

        var matches = LocalOcr.MatchTargets(scan, query, exact);
        var actual = matches.Length;
        var matched = requested.HasValue ? actual == requested.Value : present ? actual > 0 : actual == 0;
        if (!matched) return (false, null, actual, scan.Language);

        var items = matches.Take(20).Select(m => new
        {
            index = m.Index,
            text = m.Text,
            bounds = new { x = m.ScreenBounds.Left - winRect.Left, y = m.ScreenBounds.Top - winRect.Top, width = m.ScreenBounds.Width, height = m.ScreenBounds.Height }
        }).ToArray();
        return (true, new
        {
            verification = "passed",
            source = "windows_ocr",
            language = scan.Language,
            count = actual,
            complete = true,
            items,
            elapsed_ms = totalElapsedMs ?? scan.ElapsedMs
        }, actual, scan.Language);
    }

    private object WaitOcrText(JsonElement args)
    {
        var timeout = args.Number("timeout_ms", 3000, 0, 30000);
        var clock = Stopwatch.StartNew();
        int lastCount = 0;
        string? lastLang = null;
        do
        {
            var remaining = Math.Max(250, timeout - (int)clock.ElapsedMilliseconds);
            var poll = TryPollOcrOnce(args, remaining, clock.ElapsedMilliseconds);
            if (poll.Matched) return poll.Payload!;
            lastCount = poll.LastCount;
            lastLang = poll.LastLang;
            if (clock.ElapsedMilliseconds >= timeout) break;
            ControlPresentation.Delay(120);
        } while (true);

        return new
        {
            verification = "failed",
            source = "windows_ocr",
            language = lastLang,
            count = lastCount,
            complete = true,
            elapsed_ms = clock.ElapsedMilliseconds,
            reason = "OCR text condition was not observed before timeout."
        };
    }
}
