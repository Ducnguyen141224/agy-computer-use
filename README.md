<p align="center">
  <img src=".agent/assets/logo.svg" width="112" height="112" alt="Biểu tượng AGY Computer Use">
</p>

<h1 align="center">AGY Computer Use</h1>

<p align="center">
  <strong>Plugin điều khiển máy tính Windows &amp; Google Chrome đang đăng nhập cho Antigravity</strong><br>
  Tương tác trực tiếp ứng dụng Desktop 180Hz mượt liền mạch như Codex, điều khiển tab Chrome bằng chuột ảo không chiếm chuột của bạn và đọc chữ OCR ngay trong RAM không tốn token ảnh.
</p>

<p align="center">
  <img src="docs/assets/badges/dotnet-10.svg" alt=".NET 10 C# UIA3">
  <img src="docs/assets/badges/nodejs-22.svg" alt="Node.js 22+ MCP">
  <img src="docs/assets/badges/chrome-cdp.svg" alt="Chrome CDP QuickJS">
  <img src="docs/assets/badges/windows-ocr.svg" alt="Windows OCR Zero-Token">
</p>

<p align="center">
  <a href="https://github.com/Ducnguyen141224/agy-computer-use/releases/tag/v1.2.0"><img src="docs/assets/badges/release-v1.2.0.svg" alt="Plugin Antigravity Windows v1.2.0"></a>
</p>

<p align="center"><strong>v1.3.0</strong> · 20 công cụ MCP · Chuyển động 120–240 Hz không chớp · Local OCR ~7–54 ms · 100% trong RAM</p>

<p align="center">
  <a href="https://github.com/Ducnguyen141224/agy-computer-use/releases/tag/v1.2.0">Trang phát hành</a> ·
  <a href="#tính-năng">Tính năng</a> ·
  <a href="#hướng-dẫn-cài-đặt">Hướng dẫn cài đặt</a> ·
  <a href="#cấu-trúc-dự-án">Cấu trúc dự án</a> ·
  <a href="#tài-liệu-và-kiểm-thử">Tài liệu &amp; Kiểm thử</a>
</p>

<table>
  <tr>
    <td width="33%" align="center"><img src="docs/assets/preview/desktop-mode.svg" width="100%" alt="Chế độ toàn máy tính hiện viền xanh liền mạch và điều khiển chuột chính bấm thật ở 180Hz"></td>
    <td width="33%" align="center"><img src="docs/assets/preview/browser-mode.svg" width="100%" alt="Chế độ trình duyệt nối vào Chrome đang dùng, chỉ hiện chuột ảo trong tab mà không chiếm chuột thật"></td>
    <td width="33%" align="center"><img src="docs/assets/preview/local-ocr.svg" width="100%" alt="Local Windows OCR và Set-of-Marks đọc chữ trực tiếp từ ảnh WGC RAM không tốn token ảnh"></td>
  </tr>
  <tr>
    <td align="center"><strong>Toàn máy tính 180Hz</strong></td>
    <td align="center"><strong>Chrome đang đăng nhập</strong></td>
    <td align="center"><strong>Local OCR &amp; Set-of-Marks</strong></td>
  </tr>
</table>

<p align="center"><sub>Tách bạch hai chế độ hiển thị: toàn máy tính lái chuột chính + viền xanh liền mạch; trình duyệt chỉ hiện chuột ảo trong tab và giữ tự do chuột của bạn.</sub></p>

## Tính năng

| | Bạn có thể làm gì? |
| --- | --- |
| **Điều khiển Desktop mượt 180Hz &amp; UIA chạy ngầm** | Đọc cây giao diện phân cấp gọn (`format: "tree"`, tự gộp cả popup/dialog con) qua `CUIAutomation8`, hỗ trợ chạy ngầm `background: true` không cướp tiêu điểm, hoặc lái trực tiếp **chuột chính** với viền xanh `#31A8FF` + thanh trạng thái `Antigravity is using your computer · ESC to cancel` giữ sáng liền mạch suốt cả luồng. |
| **Chrome đang dùng không chiếm chuột** | Mặc định nối thẳng vào **Google Chrome bạn đang mở** qua **AGY Chrome Extension** không cần hỏi quyền (tự động gom mọi tab công việc vào Tab Group **`Antigravity`** gọn gàng, bật sẵn CDP Focus Emulation cho tab nền, hỗ trợ `claim_tab` fail-closed và `mark_deliverable` giữ mở tab kết quả). Tắt hẳn viền màn hình, chỉ vẽ **con trỏ ảo 180Hz gói gọn bên trong đúng tab công việc** — tự biến mất ngay nếu bạn chuyển sang tab khác. |
| **Dán thông minh bảo toàn Clipboard &amp; Chọn chữ** | Hỗ trợ `paste` đa định dạng (`text` + `HTML Format`) tự động sao lưu và khôi phục nguyên trạng clipboard của bạn trên Desktop (hoặc dán ảo `ClipboardEvent` 0-clipboard trên Chrome), kèm `select_text` chọn chính xác cụm từ theo `prefix`/`suffix`. |
| **Local Windows OCR `0` Token ảnh** | Tích hợp `Windows.Media.Ocr` ngay trong C# đọc chữ và tọa độ nút trực tiếp từ bộ đệm `Windows.Graphics.Capture` trong RAM (~`7–54 ms`) cho cửa sổ mù UIA (DirectX, giả lập Android, Java, RDP, thẻ `<canvas>`, PDF) mà không cần gửi ảnh lớn lên model. |
| **Hybrid Set-of-Marks &amp; X-Ray** | Kết hợp đánh số phần tử UIA/DOM với nhãn chữ OCR (`annotate: true, include_ocr: true`) chống đè nhãn và tự lọc nút bị thanh sticky header che khuất (`occluded: true`). Khi bị hộp thoại modal chặn, tự trả về chi tiết cửa sổ cản đường và danh sách `candidates` gợi ý. |
| **Hiểu tiếng Việt &amp; SPA hiện đại** | Tìm nút, ô nhập không phân biệt dấu tiếng Việt (`exact: false`, xử lý cả `đ/Đ` và Unicode tổ hợp/dựng sẵn), duyệt xuyên `iframe` (`include_iframes: true`), điền mượt `contenteditable` phức tạp và gom thay đổi giao diện sau thao tác (`observe_after: "diff"`). |
| **Gộp luồng bằng QuickJS Stateful Handles** | Chạy liền mạch chuỗi 20–60 thao tác qua `desktop_run` với đối tượng giữ trạng thái `desktop.bindApp()` / `browser.openTab()` / `browser.bindTab()` trong sandbox QuickJS/WASM 32 MiB chỉ với 1 lần gọi MCP, không ghi bất kỳ ảnh chụp hay log nào ra ổ cứng. |
| **Dừng tức thì bằng `ESC` hoặc Chuột thật** | Kèm sẵn bộ Rules, Skill và subagent `computer-operator`. Bấm phím **`ESC`** hoặc **chủ động bấm chuột thật** trong lúc lái Desktop để Antigravity nhường quyền ngay lập tức (`USER_STOPPED`); hỗ trợ `handoff` khi bạn tự nhập 2FA hoặc mật khẩu. |

## Hướng dẫn cài đặt

### 1. Cài đặt tự động bằng 1 cú nhấp đúp

1. Cài sẵn **[Node.js 22 LTS trở lên](https://nodejs.org/)**, **[.NET 10 SDK kèm Windows Desktop Runtime](https://dotnet.microsoft.com/download/dotnet/10.0)** và **Google Chrome 144+** (hoặc Edge).
2. Clone dự án về máy rồi nhấp đúp tệp **[caidatnhanh.bat](caidatnhanh.bat)** (hoặc chạy `.\caidatnhanh.bat` trong terminal).
3. Trình cài đặt sẽ **tự động làm toàn bộ**: tải thư viện, biên dịch engine C# `.NET 10`, đóng gói và nạp thẳng Plugin (gồm MCP Server, Rules tự nhận diện, Skill và subagent `computer-operator`) vào Antigravity mà không cần chép sửa JSON thủ công. Sau khi báo hoàn tất, bấm **Refresh MCP servers** trong Antigravity là dùng được ngay.

> **Lưu ý khi đổi thư mục**: Plugin tham chiếu trực tiếp tới bộ thực thi tại chỗ của dự án; nếu bạn dời thư mục sang ổ đĩa khác, chỉ cần nhấp đúp lại [caidatnhanh.bat](caidatnhanh.bat) để tự cập nhật đường dẫn.

### 2. Cài AGY Chrome Extension (Chỉ làm 1 lần — Vĩnh viễn không hỏi quyền &amp; tự gom Tab Group `Antigravity`)

Để không bao giờ phải bấm popup *"Allow remote debugging?"* của Chrome 144+ mỗi khi mở lại IDE hoặc khởi động lại máy, hãy nạp tiện ích mở rộng đi kèm dự án:

1. Nhấp đúp **[cai-extension-chrome.bat](cai-extension-chrome.bat)** (tự động đăng ký Native Messaging Bridge và chép sẵn đường dẫn thư mục `extension` vào Clipboard).
2. Mở tab mới trên profile Chrome bạn muốn dùng và truy cập **`chrome://extensions`**.
3. Bật công tắc **Developer mode** (*Chế độ dành cho nhà phát triển*) ở góc phải trên $\rightarrow$ bấm **Load unpacked** (*Tải tiện ích đã giải nén*) $\rightarrow$ nhấn **`Ctrl + V`** rồi **`Enter`** (chọn thư mục `extension`).
4. Từ lúc này, Antigravity kết nối tức thì (`0 ms`, vĩnh viễn không hiện popup xin quyền), **chỉ gắn vào đúng tab công việc** trong nhóm tab màu xanh **`Antigravity`** trên thanh tab Chrome và không bao giờ chạm vào các tab cá nhân của bạn. *(Nếu một profile chưa cài extension, hệ thống vẫn hỗ trợ fallback qua `chrome://inspect/#remote-debugging`)*.

<details>
<summary><strong>Tùy chọn nâng cao cho lập trình viên (CLI <code>agy-desktop</code> &amp; C ABI)</strong></summary>

Ngoài MCP trong Antigravity, dự án hỗ trợ điều khiển trực tiếp qua dòng lệnh CLI trong RAM hoặc thư viện C ABI (`ffi/bin/agy_desktop.dll`):

```powershell
node src/cli.mjs windows --query calculator
node src/cli.mjs ocr --window-id 'ID_CUA_SO'
node src/cli.mjs click-ocr 'ID_CUA_SO' 'Equals'
node src/cli.mjs snap-right 'ID_CUA_SO'
node src/cli.mjs daemon-stop
```

Để biên dịch và kiểm thử thư viện C ABI trên Windows x64 (tự tải Zig kiểm tra SHA-256): chạy `npm run build:ffi` và `npm run test:ffi`. Nếu dùng bản IDE có đường dẫn cấu hình riêng, có thể chạy `.\setup.ps1 -Register -ConfigPath "ĐƯỜNG_DẪN_MCP_CONFIG.json"`.

</details>

## Cấu trúc dự án

| Thư mục | Nội dung |
| --- | --- |
| [native/](native/) | Engine C# `.NET 10` gọi trực tiếp COM UIA3, `Windows.Graphics.Capture`, `Windows.Media.Ocr` ([LocalOcr.cs](native/LocalOcr.cs)) và hệ thống overlay 120–240Hz. |
| [extension/](extension/) | Tiện ích Chrome Manifest V3 kết nối ngầm không popup, cô lập debugger theo tab và tự động gom nhóm tab **`Antigravity`**. |
| [src/](src/) | MCP Server Node.js, Local Extension Relay Hub ([extension-hub.mjs](src/extension-hub.mjs)), bộ điều khiển trình duyệt CDP/Playwright, QuickJS/WASM worker và giao diện CLI trong RAM. |
| [.agent/](.agent/) | Bộ quy tắc tự động định tuyến ([AGENTS.md](.agent/rules/AGENTS.md)), hướng dẫn kỹ năng ([SKILL.md](.agent/skills/agy-computer-use/SKILL.md)), subagent `computer-operator` và biểu tượng plugin. |
| [ffi/](ffi/) | Header `agy_desktop.h` và mã nguồn cầu nối C ABI trên Windows x64. |
| [scripts/](scripts/) | Kịch bản đóng gói plugin Antigravity và bộ kiểm thử tích hợp thực tế (Desktop, Chrome, Edge, OCR). |
| [tests/](tests/) | Unit tests giao thức/schema, ứng dụng mẫu WinForms/WPF (`DesktopFixture`) và bộ đo kiểm native `CodexSmoke`. |

## Tài liệu và Kiểm thử

<details>
<summary><strong>Danh mục 20 công cụ MCP cố định (13 Desktop + 7 Browser)</strong></summary>

| Công cụ | Vai trò chính |
| --- | --- |
| `desktop_windows` · `desktop_observe` · `desktop_find` | Liệt kê cửa sổ, đọc cây UIA gọn có diff trong RAM, tự phát hiện cửa sổ mù UIA (`uia_blind: true`) và tìm kiếm bỏ dấu tiếng Việt. |
| `desktop_read` · `desktop_query` · `desktop_capture` | Đọc văn bản UIA nhiều trang (`collect`), đọc **Local OCR `0` token ảnh** (`operation: "ocr"`), đợi chữ/sự kiện (`ocr_wait`, `watch`) và chụp ảnh đánh số Hybrid Set-of-Marks. |
| `desktop_act` · `desktop_batch` · `desktop_run` | Thực thi thao tác đơn (`click`, `click_ocr`, `click_mark`, `set_value`, `drag`...), chuỗi lệnh kiểm tra trước hoặc kịch bản QuickJS nhiều bước giữ `state`. |
| `desktop_system` · `desktop_session` · `desktop_context` · `desktop_help` | Mở/đóng ứng dụng, chia cửa sổ chuẩn DWM (`snap_left`, `snap_right`, `center_window`, `set_topmost`), clipboard, thông báo, quản lý phiên và nạp 11 tài liệu hướng dẫn (`agy://guides/*`). |
| `browser_session` · `browser_tabs` · `browser_dialog` | Gắn vào Chrome đang chạy (`existing`) hoặc mở Chrome/Edge riêng (`isolated` kèm profile bền vững), quản lý tab công việc độc lập, bàn giao 2FA (`handoff`) và xử lý hộp thoại JS. |
| `browser_read` · `browser_act` · `browser_wait` · `browser_capture` | Đọc snapshot DOM gọn (`b1, b2...`), đọc/click OCR trên `<canvas>` &amp; PDF (`ocr`, `click_ocr`), tự chờ SPA ổn định (`observe_after: "diff"`) và chụp đánh số trực quan. |

</details>

Toàn bộ dữ liệu quan sát, ảnh chụp tạm và mã tham chiếu chỉ nằm trong RAM, tự hủy khi kết thúc phiên và **không lưu bất kỳ tệp ảnh hay nhật ký màn hình nào ra đĩa**. Để chạy bộ kiểm thử tự động trên máy:

```powershell
npm run build
npm test
npm run test:codex
npm run test:browser
npm run test:browser:codex
```

- [Mã nguồn Local Windows OCR C#](native/LocalOcr.cs) · [Bộ hiển thị con trỏ &amp; viền 180Hz](native/ControlPresentation.cs)
- [Bộ điều khiển Chrome CDP &amp; SPA](src/browser-controller.mjs) · [QuickJS Workflow Runtime](src/runtime-worker.mjs)
- [Quy tắc tự động kích hoạt trong Antigravity](.agent/rules/AGENTS.md) · [Tài liệu kỹ năng đầy đủ](.agent/skills/agy-computer-use/SKILL.md)

<p align="center"><sub>AGY Computer Use · Plugin điều khiển Windows &amp; Chrome cho Google Antigravity</sub></p>
