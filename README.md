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

<p align="center"><strong>v1.2.0</strong> · 20 công cụ MCP · Chuyển động 120–240 Hz không chớp · Local OCR ~7–54 ms · 100% trong RAM</p>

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
| **Điều khiển Desktop mượt 180Hz** | Đọc cây giao diện Windows qua `CUIAutomation8` (`BuildCache`), tự cuộn phần tử khuất tầm nhìn và lái trực tiếp **chuột chính** theo quỹ đạo mượt Minimum-Jerk để click vật lý thật. Viền xanh `#31A8FF` + thanh trạng thái giữ sáng liền mạch suốt cả luồng, không chớp tắt giữa các bước. |
| **Chrome đang dùng không chiếm chuột** | Mặc định nối thẳng vào **Google Chrome bạn đang mở** (giữ nguyên phiên đăng nhập Facebook, Gmail, Dashboard...) mà không đụng tới tab cá nhân. Trong chế độ này, plugin **tắt viền màn hình** và chỉ vẽ một **con trỏ ảo độc lập 180Hz** bấm bên trong tab công việc — chuột thật của bạn hoàn toàn rảnh tay. |
| **Local Windows OCR `0` Token ảnh** | Tích hợp `Windows.Media.Ocr` ngay trong C# đọc chữ và tọa độ nút trực tiếp từ bộ đệm `Windows.Graphics.Capture` trong RAM (~`7–54 ms`) cho cửa sổ mù UIA (DirectX, giả lập Android, Java, RDP, thẻ `<canvas>`, PDF) mà không cần gửi ảnh lớn lên model. |
| **Hybrid Set-of-Marks &amp; X-Ray** | Kết hợp đánh số phần tử UIA/DOM với nhãn chữ OCR (`annotate: true, include_ocr: true`) chống đè nhãn và tự lọc nút bị thanh sticky header che khuất (`occluded: true`). Khi bị hộp thoại modal chặn, tự trả về chi tiết cửa sổ cản đường và danh sách `candidates` gợi ý. |
| **Hiểu tiếng Việt &amp; SPA hiện đại** | Tìm nút, ô nhập không phân biệt dấu tiếng Việt (`exact: false`, xử lý cả `đ/Đ` và Unicode tổ hợp/dựng sẵn), điền mượt trình soạn thảo `contenteditable` phức tạp và gom thay đổi giao diện sau thao tác ngay trong 1 vòng gọi (`observe_after: "diff"`). |
| **Gộp luồng bằng QuickJS trong RAM** | Chạy liền mạch chuỗi 10–20 thao tác qua `desktop_run` (`desktop.*` và `browser.*` trong sandbox QuickJS/WASM 32 MiB) chỉ với 1 lần gọi MCP, giữ biến `state` xuyên suốt phiên mà không ghi bất kỳ ảnh chụp hay log nào ra ổ cứng. |
| **Tự động nhận diện &amp; Dừng khẩn cấp `ESC`** | Kèm sẵn bộ Rules, Skill và subagent `computer-operator` để Antigravity tự biết khi nào cần gọi plugin. Bấm phím **`ESC`** bất kỳ lúc nào để ngắt toàn bộ thao tác ngay lập tức (`USER_STOPPED`); hỗ trợ `handoff` nhường quyền khi bạn tự nhập 2FA hoặc mật khẩu. |

## Hướng dẫn cài đặt

### 1. Yêu cầu hệ thống

- **Hệ điều hành**: Windows 10 (2004 trở lên) hoặc Windows 11 x64 (màn hình desktop đang mở khóa).
- **Môi trường biên dịch**: [Node.js 22 LTS trở lên](https://nodejs.org/) và [.NET 10 SDK kèm Windows Desktop Runtime](https://dotnet.microsoft.com/download/dotnet/10.0).
- **Trình duyệt**: Google Chrome 144+ (cho chế độ nối phiên đăng nhập sẵn) hoặc Microsoft Edge.

### 2. Cài đặt tự động vào Google Antigravity

1. Mở **PowerShell**, clone kho mã nguồn và chạy script thiết lập tự động [setup.ps1](setup.ps1):

```powershell
git clone https://github.com/Ducnguyen141224/agy-computer-use.git
cd agy-computer-use
.\setup.ps1 -Register
```

2. Nếu bạn dùng **Antigravity CLI (`agy`)** để nạp đầy đủ cả gói Plugin (gồm MCP Server, Rules tự động kích hoạt, Skill và Subagent `computer-operator`), chạy thêm:

```powershell
agy plugin validate .\plugin --strict
agy plugin install .\plugin
```

3. Mở **Antigravity**, vào mục quản lý MCP / Plugins và bấm **Refresh MCP servers** để nhận diện trọn bộ 20 công cụ.

> **Lưu ý**: Gói plugin trỏ trực tiếp tới thư mục biên dịch tại chỗ của dự án. Nếu bạn di chuyển thư mục dự án sang ổ đĩa khác, hãy chạy lại `.\setup.ps1 -Register` và `agy plugin install .\plugin`.

### 3. Bật kết nối với Google Chrome đang dùng (Chỉ làm 1 lần)

Để plugin mở tab công việc trực tiếp ngay trên cửa sổ Chrome đã đăng nhập sẵn của bạn:

1. Mở một tab mới trên Google Chrome và truy cập địa chỉ: `chrome://inspect/#remote-debugging`
2. Tích bật tùy chọn **Allow remote debugging for this browser instance**.
3. Trong lần đầu tiên Antigravity kết nối vào phiên Chrome, hộp thoại xác nhận bảo mật của Chrome sẽ hiện lên — bấm **Allow (Cho phép)**. Khi xong việc (`browser_session end` hoặc bấm `ESC`), plugin chỉ đóng đúng tab công việc do nó tạo ra và giữ nguyên toàn bộ tab cá nhân của bạn.

<details>
<summary><strong>Cấu hình thủ công <code>mcp_config.json</code> hoặc chạy qua CLI / C ABI</strong></summary>

#### Đăng ký vào đường dẫn cấu hình tùy chỉnh

Nếu bản Antigravity IDE của bạn lưu cấu hình ở đường dẫn riêng, truyền thêm tham số `-ConfigPath` (script giữ nguyên mọi MCP server khác đang có):

```powershell
.\setup.ps1 -Register -ConfigPath "$env:USERPROFILE\.gemini\antigravity-ide\mcp_config.json"
```

Hoặc chép nội dung file `antigravity.mcp.json` vừa sinh ra vào khối `mcpServers`:

```json
{
  "mcpServers": {
    "agy-computer-use": {
      "command": "node",
      "args": ["D:\\tool\\computer-use-agy\\src\\server.mjs"],
      "tools": {
        "desktop_windows": { "eager": true },
        "browser_session": { "eager": true }
      }
    }
  }
}
```

#### Sử dụng qua dòng lệnh CLI (`agy-desktop`) và thư viện C ABI

```powershell
node src/cli.mjs windows --query calculator
node src/cli.mjs ocr --window-id 'ID_CUA_SO'
node src/cli.mjs click-ocr 'ID_CUA_SO' 'Equals'
node src/cli.mjs snap-right 'ID_CUA_SO'
node src/cli.mjs daemon-stop
```

Để biên dịch thêm thư viện liên kết động C ABI (`ffi/bin/agy_desktop.dll` qua Zig): chạy `npm run build:ffi` và `npm run test:ffi`.

</details>

## Cấu trúc dự án

| Thư mục | Nội dung |
| --- | --- |
| [native/](native/) | Engine C# `.NET 10` gọi trực tiếp COM UIA3, `Windows.Graphics.Capture`, `Windows.Media.Ocr` ([LocalOcr.cs](native/LocalOcr.cs)) và hệ thống overlay 120–240Hz. |
| [src/](src/) | MCP Server Node.js, bộ điều khiển trình duyệt CDP/Playwright, QuickJS/WASM worker và giao diện CLI trong RAM. |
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
