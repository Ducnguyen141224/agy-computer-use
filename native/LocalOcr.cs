using System.Buffers;
using System.Collections.Concurrent;
using System.Diagnostics;
using System.Drawing;
using System.Drawing.Drawing2D;
using System.Drawing.Imaging;
using System.IO;
using System.Runtime.InteropServices;
using System.Runtime.InteropServices.WindowsRuntime;
using System.Text;
using Windows.Globalization;
using Windows.Graphics.Imaging;
using Windows.Media.Ocr;

namespace AgyComputerUse;

internal static class LocalOcr
{
    internal sealed record OcrWordHit(string Text, Rectangle ScreenBounds, int ScreenX, int ScreenY, int PhraseIndex);
    internal sealed record OcrPhraseHit(int Index, string Text, Rectangle ScreenBounds, int ScreenX, int ScreenY, OcrWordHit[] Words);
    internal sealed record OcrScanResult(
        string Text,
        string Language,
        string[] AvailableLanguages,
        double Scale,
        int RowCount,
        OcrPhraseHit[] Phrases,
        OcrWordHit[] Words,
        long ElapsedMs);
    internal sealed record OcrTargetMatch(int Index, string Text, Rectangle ScreenBounds, int ScreenX, int ScreenY);

    private static readonly ConcurrentDictionary<string, OcrEngine> EngineCache = new(StringComparer.OrdinalIgnoreCase);

    [DllImport("ntdll.dll", ExactSpelling = true)]
    private static extern void RtlMoveMemory(IntPtr dst, IntPtr src, nuint length);

    internal static string[] AvailableLanguages()
    {
        try { return OcrEngine.AvailableRecognizerLanguages.Select(l => l.LanguageTag).ToArray(); }
        catch { return []; }
    }

    internal static OcrEngine ResolveEngine(string? requestedLanguage, out string[] available)
    {
        available = AvailableLanguages();
        var req = string.IsNullOrWhiteSpace(requestedLanguage) ? "auto" : requestedLanguage.Trim();
        if (EngineCache.TryGetValue(req, out var cached)) return cached;

        if (req.Equals("auto", StringComparison.OrdinalIgnoreCase))
        {
            var autoEngine = OcrEngine.TryCreateFromUserProfileLanguages();
            if (autoEngine == null)
            {
                var ime = Language.CurrentInputMethodLanguageTag;
                if (!string.IsNullOrWhiteSpace(ime) && Language.IsWellFormed(ime))
                    autoEngine = OcrEngine.TryCreateFromLanguage(new Language(ime));
            }
            if (autoEngine == null)
            {
                foreach (var lang in OcrEngine.AvailableRecognizerLanguages)
                {
                    autoEngine = OcrEngine.TryCreateFromLanguage(lang);
                    if (autoEngine != null) break;
                }
            }
            if (autoEngine == null)
                throw new DesktopError("OCR_UNAVAILABLE", "No Windows OCR recognizer language pack is installed.", new { available_languages = available });
            EngineCache[req] = autoEngine;
            return autoEngine;
        }

        if (!Language.IsWellFormed(req))
            throw new DesktopError("INVALID_ARGUMENT", $"Malformed OCR language tag '{req}'.", new { requested_language = req, available_languages = available });

        var engine = OcrEngine.TryCreateFromLanguage(new Language(req));
        if (engine == null)
        {
            var primary = req.Split('-')[0];
            var fallbackLang = OcrEngine.AvailableRecognizerLanguages.FirstOrDefault(
                l => string.Equals(l.LanguageTag.Split('-')[0], primary, StringComparison.OrdinalIgnoreCase));
            if (fallbackLang != null) engine = OcrEngine.TryCreateFromLanguage(fallbackLang);
        }
        if (engine == null)
        {
            throw new DesktopError(
                "OCR_LANGUAGE_UNAVAILABLE",
                $"Windows OCR language '{req}' is not installed. Available: {(available.Length == 0 ? "none" : string.Join(", ", available))}.",
                new { requested_language = req, available_languages = available });
        }
        EngineCache[req] = engine;
        return engine;
    }

    internal static SoftwareBitmap ToSoftwareBitmap(Bitmap bitmap)
    {
        int w = bitmap.Width, h = bitmap.Height;
        int rowBytes = checked(w * 4);
        var rect = new Rectangle(0, 0, w, h);
        var data = bitmap.LockBits(rect, ImageLockMode.ReadOnly, PixelFormat.Format32bppArgb);
        try
        {
            var sb = new SoftwareBitmap(BitmapPixelFormat.Bgra8, w, h, BitmapAlphaMode.Ignore);
            try
            {
                using var buf = sb.LockBuffer(BitmapBufferAccessMode.Write);
                using var memRef = buf.CreateReference();
                if (WindowsRuntimeMarshal.TryGetDataUnsafe(memRef, out var dstPtr, out var cap))
                {
                    var plane = buf.GetPlaneDescription(0);
                    var dstBase = dstPtr + plane.StartIndex;
                    long required = (long)plane.Stride * (h - 1) + rowBytes;
                    if (dstBase != IntPtr.Zero && plane.StartIndex >= 0 && (long)plane.StartIndex + required <= cap)
                    {
                        if (data.Stride == rowBytes && plane.Stride == rowBytes)
                            RtlMoveMemory(dstBase, data.Scan0, (nuint)((long)rowBytes * h));
                        else
                            for (int y = 0; y < h; y++)
                                RtlMoveMemory(dstBase + y * plane.Stride, data.Scan0 + y * data.Stride, (nuint)rowBytes);
                        return sb;
                    }
                }
            }
            catch { sb.Dispose(); throw; }
            sb.Dispose();

            int total = checked(rowBytes * h);
            var rented = ArrayPool<byte>.Shared.Rent(total);
            try
            {
                if (data.Stride == rowBytes) Marshal.Copy(data.Scan0, rented, 0, total);
                else for (int y = 0; y < h; y++) Marshal.Copy(data.Scan0 + y * data.Stride, rented, y * rowBytes, rowBytes);
                return SoftwareBitmap.CreateCopyFromBuffer(rented.AsBuffer(0, total), BitmapPixelFormat.Bgra8, w, h, BitmapAlphaMode.Ignore);
            }
            finally { ArrayPool<byte>.Shared.Return(rented); }
        }
        finally { bitmap.UnlockBits(data); }
    }

    internal static OcrScanResult RecognizePngBytes(byte[] pngBytes, string? language = null, int timeoutMs = 4000)
    {
        using var ms = new MemoryStream(pngBytes, writable: false);
        using var bmp = new Bitmap(ms);
        return RecognizeBitmap(bmp, new Rectangle(0, 0, bmp.Width, bmp.Height), language, timeoutMs);
    }

    internal static OcrScanResult RecognizeBitmap(Bitmap sourceBitmap, Rectangle screenRegion, string? language = null, int timeoutMs = 5000)
    {
        var sw = Stopwatch.StartNew();
        int cropW = sourceBitmap.Width, cropH = sourceBitmap.Height;
        if (cropW <= 0 || cropH <= 0)
            throw new DesktopError("CAPTURE_UNAVAILABLE", "OCR source bitmap is empty.");

        var engine = ResolveEngine(language, out var available);
        int maxDim = (int)Math.Min(OcrEngine.MaxImageDimension, 8192u);
        double maxAllowed = (double)maxDim / Math.Max(cropW, cropH);
        // Fast path: 1.0x zero-copy directly from WGC/RAM bitmap (~15-35ms on typical UI regions).
        // Upscale 2.0x upfront only for tiny crops (<160x44), or as an automatic fallback if 1.0x finds 0 words on a small region.
        double targetScale = maxAllowed < 1.0
            ? maxAllowed
            : (cropW < 160 || cropH < 44) ? Math.Min(2.0, maxAllowed) : 1.0;

        (OcrResult Result, int OcrW, int OcrH, double ScaleX) RunPass(double scale)
        {
            int w = Math.Clamp((int)Math.Round(cropW * scale), 1, maxDim);
            int h = Math.Clamp((int)Math.Round(cropH * scale), 1, maxDim);
            Bitmap? scaled = null;
            SoftwareBitmap? sb = null;
            try
            {
                var targetBmp = sourceBitmap;
                if (w != cropW || h != cropH)
                {
                    scaled = new Bitmap(w, h, PixelFormat.Format32bppArgb);
                    using var g = Graphics.FromImage(scaled);
                    g.CompositingMode = CompositingMode.SourceCopy;
                    g.InterpolationMode = InterpolationMode.HighQualityBicubic;
                    g.PixelOffsetMode = PixelOffsetMode.Half;
                    g.SmoothingMode = SmoothingMode.None;
                    g.DrawImage(sourceBitmap, new Rectangle(0, 0, w, h), new Rectangle(0, 0, cropW, cropH), GraphicsUnit.Pixel);
                    targetBmp = scaled;
                }
                sb = ToSoftwareBitmap(targetBmp);
                var waitBudget = Math.Clamp(timeoutMs - (int)sw.ElapsedMilliseconds, 200, 8000);
                var res = engine.RecognizeAsync(sb).AsTask().WaitAsync(TimeSpan.FromMilliseconds(waitBudget)).GetAwaiter().GetResult();
                return (res, w, h, (double)w / cropW);
            }
            finally
            {
                sb?.Dispose();
                scaled?.Dispose();
            }
        }

        int ocrW, ocrH;
        double scaleX;
        OcrResult ocrResult;
        try
        {
            (ocrResult, ocrW, ocrH, scaleX) = RunPass(targetScale);
            if ((ocrResult.Lines == null || ocrResult.Lines.Count == 0)
                && targetScale == 1.0
                && maxAllowed >= 1.8
                && (long)cropW * cropH <= 260_000
                && sw.ElapsedMilliseconds + 250 < timeoutMs)
            {
                (ocrResult, ocrW, ocrH, scaleX) = RunPass(Math.Min(2.0, maxAllowed));
            }
        }
        catch (TimeoutException)
        {
            throw new DesktopError("OCR_TIMEOUT", "Local Windows OCR exceeded the time budget.");
        }

        double mapX = (double)screenRegion.Width / ocrW;
        double mapY = (double)screenRegion.Height / ocrH;

        Rectangle MapRect(Windows.Foundation.Rect r)
        {
            int l = screenRegion.Left + (int)Math.Floor(r.X * mapX);
            int t = screenRegion.Top + (int)Math.Floor(r.Y * mapY);
            int rr = screenRegion.Left + (int)Math.Ceiling((r.X + r.Width) * mapX);
            int b = screenRegion.Top + (int)Math.Ceiling((r.Y + r.Height) * mapY);
            var clamped = Rectangle.Intersect(Rectangle.FromLTRB(l, t, Math.Max(l + 1, rr), Math.Max(t + 1, b)), screenRegion);
            return clamped.Width > 0 && clamped.Height > 0
                ? clamped
                : new Rectangle(Math.Clamp(l, screenRegion.Left, screenRegion.Right - 1), Math.Clamp(t, screenRegion.Top, screenRegion.Bottom - 1), 1, 1);
        }

        var rawSegments = new List<(string Text, Rectangle Bounds, List<(string Text, Rectangle Bounds)> Words)>();
        if (ocrResult.Lines != null)
        foreach (var line in ocrResult.Lines)
        {
            var words = line.Words;
            if (words == null || words.Count == 0) continue;
            var curWords = new List<OcrWord> { words[0] };

            void FlushSegment(List<OcrWord> seg)
            {
                var mappedWords = new List<(string Text, Rectangle Bounds)>(seg.Count);
                Rectangle union = Rectangle.Empty;
                var sbText = new StringBuilder();
                foreach (var w in seg)
                {
                    if (string.IsNullOrWhiteSpace(w.Text)) continue;
                    var wb = MapRect(w.BoundingRect);
                    mappedWords.Add((w.Text.Trim(), wb));
                    union = union.IsEmpty ? wb : Rectangle.Union(union, wb);
                    if (sbText.Length > 0) sbText.Append(' ');
                    sbText.Append(w.Text.Trim());
                }
                if (mappedWords.Count > 0 && sbText.Length > 0)
                    rawSegments.Add((sbText.ToString(), union, mappedWords));
            }

            for (int i = 1; i < words.Count; i++)
            {
                var prev = words[i - 1].BoundingRect;
                var cur = words[i].BoundingRect;
                var minH = Math.Max(1.0, Math.Min(prev.Height, cur.Height));
                var gap = cur.X - (prev.X + prev.Width);
                if (gap > 0.95 * minH)
                {
                    FlushSegment(curWords);
                    curWords = [words[i]];
                }
                else
                {
                    curWords.Add(words[i]);
                }
            }
            FlushSegment(curWords);
        }

        // Visual row-band grouping (fixes column-first ordering in multi-column layouts)
        var sortedByTop = rawSegments.OrderBy(s => s.Bounds.Top).ThenBy(s => s.Bounds.Left).ToList();
        var rows = new List<List<(string Text, Rectangle Bounds, List<(string Text, Rectangle Bounds)> Words)>>();
        foreach (var seg in sortedByTop)
        {
            var segCy = seg.Bounds.Top + seg.Bounds.Height * 0.5;
            List<(string Text, Rectangle Bounds, List<(string Text, Rectangle Bounds)> Words)>? bestRow = null;
            foreach (var row in rows)
            {
                var rTop = row.Min(x => x.Bounds.Top);
                var rBot = row.Max(x => x.Bounds.Bottom);
                var rH = Math.Max(1, rBot - rTop);
                var rCy = rTop + rH * 0.5;
                var overlap = Math.Min(rBot, seg.Bounds.Bottom) - Math.Max(rTop, seg.Bounds.Top);
                var minH = Math.Max(1, Math.Min(rH, seg.Bounds.Height));
                if (overlap >= 0.42 * minH || Math.Abs(segCy - rCy) <= 0.45 * Math.Max(rH, seg.Bounds.Height))
                {
                    bestRow = row;
                    break;
                }
            }
            if (bestRow != null) bestRow.Add(seg);
            else rows.Add([seg]);
        }

        rows.Sort((a, b) => a.Min(x => x.Bounds.Top).CompareTo(b.Min(x => x.Bounds.Top)));

        var finalPhrases = new List<OcrPhraseHit>(rawSegments.Count);
        var finalWords = new List<OcrWordHit>();
        var fullText = new StringBuilder();
        var phraseIdx = 0;

        foreach (var row in rows)
        {
            row.Sort((a, b) => a.Bounds.Left.CompareTo(b.Bounds.Left));
            if (fullText.Length > 0) fullText.Append('\n');
            for (int r = 0; r < row.Count; r++)
            {
                var seg = row[r];
                if (r > 0) fullText.Append("  ");
                fullText.Append(seg.Text);
                phraseIdx++;
                var wordHits = new OcrWordHit[seg.Words.Count];
                for (int wi = 0; wi < seg.Words.Count; wi++)
                {
                    var wb = seg.Words[wi].Bounds;
                    var wh = new OcrWordHit(seg.Words[wi].Text, wb, wb.Left + wb.Width / 2, wb.Top + wb.Height / 2, phraseIdx);
                    wordHits[wi] = wh;
                    finalWords.Add(wh);
                }
                var pb = seg.Bounds;
                finalPhrases.Add(new OcrPhraseHit(phraseIdx, seg.Text, pb, pb.Left + pb.Width / 2, pb.Top + pb.Height / 2, wordHits));
            }
        }

        sw.Stop();
        return new OcrScanResult(
            fullText.ToString(),
            engine.RecognizerLanguage.LanguageTag,
            available,
            scaleX,
            rows.Count,
            finalPhrases.ToArray(),
            finalWords.ToArray(),
            sw.ElapsedMilliseconds);
    }

    internal static OcrTargetMatch[] MatchTargets(OcrScanResult scan, string query, bool exact)
    {
        var cleanQuery = string.Join(' ', (query ?? "").Split((char[]?)null, StringSplitOptions.RemoveEmptyEntries));
        if (cleanQuery.Length == 0) return [];
        var foldedQuery = DesktopService.FoldSearchText(cleanQuery);

        bool TextMatch(string candidate)
        {
            var cleanCand = string.Join(' ', candidate.Split((char[]?)null, StringSplitOptions.RemoveEmptyEntries));
            if (exact) return string.Equals(cleanCand, cleanQuery, StringComparison.OrdinalIgnoreCase);
            return DesktopService.MatchesLoose(cleanCand, cleanQuery);
        }

        var matches = new List<OcrTargetMatch>();
        foreach (var phrase in scan.Phrases)
        {
            // Prefer minimal consecutive word span inside the phrase when multi-word phrase contains a tighter match
            OcrTargetMatch? bestSpan = null;
            int bestWordLen = int.MaxValue;
            var words = phrase.Words;
            for (int start = 0; start < words.Length; start++)
            {
                var sb = new StringBuilder();
                Rectangle union = Rectangle.Empty;
                for (int end = start; end < words.Length; end++)
                {
                    if (sb.Length > 0) sb.Append(' ');
                    sb.Append(words[end].Text);
                    union = union.IsEmpty ? words[end].ScreenBounds : Rectangle.Union(union, words[end].ScreenBounds);
                    var spanLen = end - start + 1;
                    if (spanLen >= bestWordLen) break;
                    var spanText = sb.ToString();
                    if (exact)
                    {
                        // In exact mode, only accept a sub-span if it equals the entire phrase OR query is isolated; never match "Save" inside "Don't Save"!
                        if (spanLen == words.Length && TextMatch(spanText))
                        {
                            bestSpan = new OcrTargetMatch(matches.Count, spanText, union, union.Left + union.Width / 2, union.Top + union.Height / 2);
                            bestWordLen = spanLen;
                        }
                    }
                    else if (TextMatch(spanText))
                    {
                        var exactFolded = foldedQuery.Length > 0 && DesktopService.FoldSearchText(spanText) == foldedQuery;
                        bestSpan = new OcrTargetMatch(matches.Count, spanText, union, union.Left + union.Width / 2, union.Top + union.Height / 2);
                        bestWordLen = spanLen;
                        if (exactFolded) break;
                    }
                }
            }
            if (bestSpan != null)
                matches.Add(bestSpan with { Index = matches.Count });
            else if (TextMatch(phrase.Text))
                matches.Add(new OcrTargetMatch(matches.Count, phrase.Text, phrase.ScreenBounds, phrase.ScreenX, phrase.ScreenY));
        }

        // Fallback when exact==true had 0 matches due to Unicode NFD/NFC or Vietnamese diacritic OCR drop
        if (matches.Count == 0 && exact && foldedQuery.Length > 0)
        {
            foreach (var phrase in scan.Phrases)
            {
                if (DesktopService.FoldSearchText(phrase.Text) == foldedQuery)
                    matches.Add(new OcrTargetMatch(matches.Count, phrase.Text, phrase.ScreenBounds, phrase.ScreenX, phrase.ScreenY));
            }
        }
        return matches.ToArray();
    }
}
