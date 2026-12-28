<p align="center">
  <img src=".agent/assets/logo.svg" width="112" height="112" alt="Biểu tượng AGY Computer Use">
</p>

<h1 align="center">AGY Computer Use</h1>

<p align="center">
  <strong>Plugin điều khiển máy tính Windows &amp; Google Chrome đang đăng nhập 100% Pure Rust cho Antigravity</strong><br>
  Hợp nhất toàn bộ vào một tệp thực thi gốc duy nhất (<code>agy-computer-use.exe</code>) + thư viện C ABI (<code>agy_desktop.dll</code>) — không cần Node.js, không cần .NET Runtime hay Playwright; tương tác Desktop 180Hz mượt liền mạch không chớp, điều khiển tab Chrome bằng chuột ảo không chiếm chuột của bạn và đọc chữ OCR ngay trong RAM không tốn token ảnh.
</p>

<p align="center">
  <img src="docs/assets/badges/pure-rust.svg" alt="Pure Rust 2021 Edition">
  <img src="docs/assets/badges/windows-rs.svg" alt="windows-rs UIA3 + WGC">
  <img src="docs/assets/badges/chrome-cdp.svg" alt="Direct CDP Antigravity Tab Group">
  <img src="docs/assets/badges/quickjs-ng.svg" alt="QuickJS-NG 32 MiB Sandbox">
  <img src="docs/assets/badges/windows-ocr.svg" alt="Windows OCR 0 Image Tokens">
</p>

<p align="center">
  <a href="https://github.com/Ducnguyen141224/agy-computer-use/releases"><img src="docs/assets/badges/release-rust.svg" alt="AGY Computer Use v2.0.1 Pure Rust"></a>
  <a href="LICENSE"><img src="docs/assets/badges/license-mit.svg" alt="Giấy phép MIT"></a>
</p>

<p align="center"><strong>v2.0.1 Pure Rust</strong> · Bộ cài giao diện 1-click <code>Setup.exe</code> · Warm WGC &amp; Batched UIA2 · Screencast-first Chrome · STA Watchdog chống treo · 20 công cụ MCP · Local OCR ~7–54 ms</p>

<p align="center">
  <a href="https://github.com/Ducnguyen141224/agy-computer-use/releases">Trang phát hành</a> ·
  <a href="#tính-năng">Tính năng</a> ·
  <a href="#hướng-dẫn-cài-đặt">Hướng dẫn cài đặt</a> ·
  <a href="#cấu-trúc-dự-án">Cấu trúc dự án</a> ·
  <a href="#tài-liệu-và-kiểm-thử">Tài liệu &amp; Kiểm thử</a> ·
  <a href="#giấy-phép">Giấy phép MIT</a>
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

**[Bản 2.0 và hướng dẫn đọc dữ liệu theo thời gian thực](docs/realtime.md)** hỗ trợ chờ DOM thay đổi, đọc phần văn bản mới và lọc nội dung khi cuộn trong một lượt QuickJS.

| | Bạn có thể làm gì? |
| --- | --- |
| **100% Pure Rust — 0 Phụ thuộc chạy ngoài** | Toàn bộ MCP Server, UIA3 COM Engine, Direct3D11 WGC Capture, WinRT Local OCR, Direct CDP 1.3 WebSocket Client, Extension Relay Hub, Chrome Native Messaging Host, Named Pipe Daemon và QuickJS-NG VM được biên dịch gọn vào **1 tệp `agy-computer-use.exe` duy nhất** (loại bỏ hoàn toàn Node.js, `.NET Runtime`, Playwright và Zig khi vận hành). |
| **Điều khiển Desktop mượt 180Hz &amp; UIA chạy ngầm** | Đọc cây giao diện phân cấp gọn (`format: "tree"`, tự gộp cả popup/dialog con) qua `CUIAutomation8` trên luồng STA COM riêng, hỗ trợ chạy ngầm `background: true` không cướp tiêu điểm, hoặc lái trực tiếp **chuột chính** với viền xanh `#31A8FF` + thanh trạng thái `Antigravity is using your computer · ESC to cancel` giữ sáng liền mạch suốt cả luồng. |
| **Chrome đang dùng không chiếm chuột** | Mặc định nối thẳng vào **Google Chrome bạn đang mở** qua **AGY Chrome Extension** không cần hỏi quyền (tự động gom mọi tab công việc vào Tab Group **`Antigravity`** gọn gàng, bật sẵn CDP Focus Emulation cho tab nền, hỗ trợ `claim_tab` fail-closed và `mark_deliverable` giữ mở tab kết quả). Tắt hẳn viền màn hình, chỉ vẽ **con trỏ ảo 180Hz gói gọn bên trong đúng tab công việc** — tự biến mất ngay nếu bạn chuyển sang tab khác. |
| **Dán thông minh bảo toàn Clipboard &amp; Chọn chữ** | Hỗ trợ `paste` đa định dạng (`CF_UNICODETEXT` + `HTML Format`) tự động sao lưu và khôi phục nguyên trạng clipboard theo `GetClipboardSequenceNumber()` trên Desktop (hoặc dán ảo `ClipboardEvent` `0`-clipboard trên Chrome), kèm `select_text` chọn chính xác cụm từ theo `prefix`/`suffix`. |
| **Local Windows OCR `0` Token ảnh** | Gọi trực tiếp WinRT `Windows.Media.Ocr` ngay từ bộ đệm `Windows.Graphics.Capture` trong RAM (~`7–54 ms`) cho cửa sổ mù UIA (DirectX, giả lập Android, Java, RDP, thẻ `<canvas>`, PDF) mà không cần gửi ảnh lớn lên model. |
| **Hybrid Set-of-Marks &amp; X-Ray** | Kết hợp đánh số phần tử UIA/DOM với nhãn chữ OCR (`annotate: true, include_ocr: true`) bằng bộ kết xuất PNG thuần Rust (`som_png`), chống đè nhãn và tự lọc nút bị thanh sticky header che khuất (`occluded: true`). Khi bị hộp thoại modal chặn, tự trả về chi tiết cửa sổ cản đường và danh sách `candidates` gợi ý. |
| **Hiểu tiếng Việt &amp; SPA hiện đại** | Tìm nút, ô nhập không phân biệt dấu tiếng Việt (`exact: false`, xử lý trọn vẹn `đ/Đ` và chuẩn hóa Unicode NFD/NFC), duyệt xuyên `iframe` (`include_iframes: true`), điền mượt `contenteditable` phức tạp và gom thay đổi giao diện sau thao tác (`observe_after: "diff"`). |
| **Gộp luồng bằng QuickJS-NG Stateful Handles** | Chạy liền mạch chuỗi 20–60 thao tác qua `desktop_run` với đối tượng giữ trạng thái `desktop.bindApp()` / `browser.openTab()` / `browser.bindTab()` trong sandbox QuickJS-NG C11 gốc 32 MiB chỉ với 1 lần gọi MCP, không ghi bất kỳ ảnh chụp hay log nào ra ổ cứng. |
| **Dừng tức thì bằng `ESC` hoặc Chuột thật** | Hook phần cứng độ trễ thấp `WH_KEYBOARD_LL` / `WH_MOUSE_LL` kèm bộ Rules, Skill và subagent `computer-operator`: bấm phím **`ESC`** hoặc **chủ động bấm chuột thật** trong lúc lái Desktop để Antigravity nhường quyền ngay lập tức (`USER_STOPPED`); hỗ trợ `handoff` khi bạn tự nhập 2FA hoặc mật khẩu. |

## Hướng dẫn cài đặt & Tự động cập nhật

### 1. Cài đặt 1-click không cần gõ lệnh (Không cần Rust, Node.js hay .NET)

- **Cách A — Tải bộ cài giao diện `.exe` 1-click *(Khuyên dùng cho mọi người dùng Windows)***:
  1. Vào trang **[GitHub Releases mới nhất](https://github.com/Ducnguyen141224/agy-computer-use/releases/latest)** và tải tệp **`AGY-Computer-Use-Setup-x64.exe`**.
  2. **Nhấp đúp chuột** mở tệp `.exe` $\rightarrow$ bấm nút **"Cài đặt ngay"** trên cửa sổ giao diện Tiếng Việt (cài xong trong `< 1 giây`, không cần giải nén `.zip`, không cần mở màn hình dòng lệnh).
  3. Sau khi hoàn tất, mở Antigravity và bấm **Refresh MCP servers** (hoặc mở cuộc trò chuyện mới) là dùng được ngay.

- **Cách B — Cài thẳng qua hệ thống Plugin của Antigravity**:
  ```powershell
  agy plugin install https://github.com/Ducnguyen141224/agy-computer-use/tree/main/antigravity-plugin
  ```
  *(Hoặc dùng 1 dòng PowerShell: `irm https://raw.githubusercontent.com/Ducnguyen141224/agy-computer-use/main/install.ps1 | iex`)*.

- **Cách C — Biên dịch trực tiếp từ mã nguồn (dành cho lập trình viên có Rust `cargo`)**:
  Clone repo về máy và nhấp đúp **[caidatnhanh.bat](caidatnhanh.bat)** (hoặc chạy `.\setup.ps1 -Register -InstallPlugin`).

### 2. Hướng dẫn dành cho AI Agent (Cài đặt &amp; Cập nhật trong &lt; 15 giây — Không biên dịch &amp; Không treo terminal)

Nếu bạn là AI Agent được giao cài đặt, cập nhật hoặc kiểm tra plugin **AGY Computer Use**, hãy làm đúng **3 bước** sau để hoàn tất trong **~10 giây**:

1. **KHÔNG `git clone` và KHÔNG tự chạy `cargo build`** nếu chỉ cài đặt hoặc cập nhật. Chạy ngay 1 lệnh PowerShell tải bản dựng sẵn (hoặc `agy-computer-use --update` nếu máy đã cài trước đó):
   ```powershell
   irm https://raw.githubusercontent.com/Ducnguyen141224/agy-computer-use/main/install.ps1 | iex
   ```
2. **TUYỆT ĐỐI KHÔNG chạy trực tiếp `agy-computer-use.exe` (không đối số), `--mcp`, `--daemon` hoặc `--extension-hub-daemon` để smoke-test**: đây là các tiến trình MCP stdio / daemon nền chờ `stdin` hoặc pipe vô thời hạn và sẽ làm terminal của bạn bị treo.
3. **Kiểm tra sau cài đặt bằng duy nhất 1 lệnh tự thoát trong `&lt; 1 giây`**:
   ```powershell
   & "$env:LOCALAPPDATA\agy-computer-use\bin\agy-computer-use.exe" --self-test
   ```
   Khi JSON trả về `"ok": true` và `"mcp_tools_count": 20` là hoàn tất — dừng ngay mọi lệnh kiểm tra khác và báo người dùng bấm **Refresh MCP servers** (hoặc mở cuộc trò chuyện mới) trong Antigravity.

### 3. Tự động cập nhật ngầm 100% (Như Chrome / VS Code)

- **Tự động hoàn toàn (Mặc định Bật)**: Sau khi cài đặt lần đầu, mỗi khi bạn mở Antigravity lên làm việc, `agy-computer-use.exe` sẽ tự kiểm tra GitHub Releases ở nền; nếu có bản mới, hệ thống **tự động tải ngầm, đối chiếu `SHA-256`, hot-swap tệp `.exe` và đồng bộ Plugin + Chrome Extension** mà không làm gián đoạn phiên đang dùng và **không bao giờ bắt cài lại Chrome Extension**.
- **Cập nhật thủ công tức thì (nếu muốn kéo bản mới ngay lập tức)**: Nhấp đúp `AGY-Computer-Use-Setup-x64.exe`, nhấp đúp **[capnhat.bat](capnhat.bat)**, hoặc gõ `agy-computer-use --update`.

> **Dành cho tác giả khi phát hành bản mới**: Chạy `.\scripts\bump-version.ps1 -Version X.Y.Z -CommitAndTag -Push` — GitHub Actions ([release.yml](.github/workflows/release.yml)) sẽ tự động biên dịch và xuất bản cả **`AGY-Computer-Use-Setup-x64.exe`** lẫn gói auto-update lên GitHub Releases.

### 4. Cài đặt &amp; Tải lại (Refresh) AGY Chrome Extension

Để không bao giờ phải bấm popup *"Allow remote debugging?"* của Chrome 144+ mỗi khi mở lại IDE hoặc khởi động lại máy, hãy nạp tiện ích mở rộng đi kèm dự án (chỉ cài **1 lần duy nhất**):

1. Nhấp đúp **[cai-extension-chrome.bat](cai-extension-chrome.bat)** (tự động đăng ký Native Messaging Bridge trỏ tới `agy-computer-use.exe --native-host` và chép sẵn đường dẫn thư mục `extension` vào Clipboard).
2. Mở tab mới trên profile Chrome bạn muốn dùng và truy cập **`chrome://extensions`**.
3. Bật công tắc **Developer mode** (*Chế độ dành cho nhà phát triển*) ở góc phải trên $\rightarrow$ bấm **Load unpacked** (*Tải tiện ích đã giải nén*) $\rightarrow$ nhấn **`Ctrl + V`** rồi **`Enter`** (chọn thư mục `extension`).
4. Từ lúc này, Antigravity kết nối tức thì (`0 ms`, vĩnh viễn không hiện popup xin quyền), **chỉ gắn vào đúng tab công việc** trong nhóm tab màu xanh **`Antigravity`** trên thanh tab Chrome và không bao giờ chạm vào các tab cá nhân của bạn. *(Nếu một profile chưa cài extension, hệ thống vẫn hỗ trợ fallback qua `chrome://inspect/#remote-debugging`)*.

#### Cách tải lại (Refresh) AGY Chrome Extension sau khi cập nhật bản mới

Tiện ích đã giải nén (`Load unpacked`) không tự tải lại file JS mới vào RAM của Chrome cho đến khi bạn làm mới theo **1 trong 3 cách** dưới đây (mất `1 giây`):

1. **Cách nhanh nhất (trên Chrome)**: Mở **`chrome://extensions`** $\rightarrow$ tìm thẻ **AGY Computer Use** $\rightarrow$ bấm biểu tượng **mũi tên xoay tròn (`↻` / Reload)** ở góc phải dưới của thẻ tiện ích.
2. **Bấm thẳng trong popup tiện ích *(từ `v1.5.5+`)***: Bấm biểu tượng **AGY Computer Use** trên thanh công cụ Chrome $\rightarrow$ bấm nút **"Tải lại tiện ích (Refresh)"**.
3. **Bằng dòng lệnh *(từ `v1.5.4+`)***: Chạy `agy-computer-use --reload-extension` trong PowerShell.

<details>
<summary><strong>Tùy chọn nâng cao cho lập trình viên (CLI gốc <code>agy-computer-use.exe</code> &amp; C ABI <code>agy_desktop.dll</code>)</strong></summary>

Tệp thực thi hợp nhất `agy-computer-use.exe` tích hợp sẵn toàn bộ các chế độ: MCP stdio server (mặc định khi chạy không đối số), `--daemon` (Named Pipe daemon trong RAM, tự thoát sau 5 phút nhàn rỗi), `--extension-hub`, `--native-host`, `--setup-extension` và giao diện CLI trực tiếp:

```powershell
.\target\release\agy-computer-use.exe windows --query calculator
.\target\release\agy-computer-use.exe ocr --window-id "ID_CUA_SO"
.\target\release\agy-computer-use.exe click-ocr "ID_CUA_SO" "Equals"
.\target\release\agy-computer-use.exe snap-right "ID_CUA_SO"
.\target\release\agy-computer-use.exe screenshot --window-id "ID_CUA_SO" --png > frame.png
.\target\release\agy-computer-use.exe daemon-stop
```

Thư viện động C ABI trên Windows x64 tương thích 100% với header [ffi/agy_desktop.h](ffi/agy_desktop.h) được xuất tự động tại `ffi\bin\agy_desktop.dll` (`agy_init`, `agy_client_create`, `agy_call`, `agy_free`, `agy_client_destroy`). Nếu dùng bản IDE có đường dẫn cấu hình MCP riêng, có thể chạy `.\setup.ps1 -Register -ConfigPath "ĐƯỜNG_DẪN_MCP_CONFIG.json"`.

</details>

## Cấu trúc dự án

Workspace Cargo gồm **8 crate Pure Rust** được phân tách rõ ràng theo miền chức năng:

| Crate / Thư mục | Nội dung |
| --- | --- |
| [crates/agy-protocol/](crates/agy-protocol/) | 20 MCP tool schemas, bộ kiểm tra hợp đồng nghiêm ngặt `validate_call`, 11 tài liệu `agy://guides/*`, trình vẽ PNG Set-of-Marks thuần Rust ([som_png.rs](crates/agy-protocol/src/som_png.rs)), `TaskContext` và các trait `VisionHooks` / `HostBridge`. |
| [crates/agy-win-core/](crates/agy-win-core/) | Engine Windows UIA3 (`CUIAutomation8` trên luồng STA COM riêng), quản lý cửa sổ/DWM snap, bàn phím/chuột, Clipboard bảo toàn dữ liệu theo sequence number và WinRT Notifications. |
| [crates/agy-win-vision/](crates/agy-win-vision/) | Direct3D11 + `Windows.Graphics.Capture` trong RAM, WinRT `Windows.Media.Ocr` ([ocr.rs](crates/agy-win-vision/src/ocr.rs)), Hybrid Set-of-Marks, hook phần cứng `ESC`/chuột thật và hệ thống overlay `UpdateLayeredWindow` 180–240Hz ([overlay.rs](crates/agy-win-vision/src/overlay.rs)). |
| [crates/agy-browser/](crates/agy-browser/) | Bộ điều khiển Chrome/Edge giao tiếp trực tiếp CDP 1.3 qua WebSocket ([controller.rs](crates/agy-browser/src/controller.rs)), `ExtensionRelayHub` cục bộ và Chrome Native Messaging Host. |
| [crates/agy-quickjs/](crates/agy-quickjs/) | Máy ảo QuickJS-NG C11 nhúng cô lập 32 MiB ([runtime.rs](crates/agy-quickjs/src/runtime.rs)) cho `desktop_run` với `desktop.bindApp()`, `browser.openTab()` và `browser.bindTab()`. |
| [crates/agy-server/](crates/agy-server/) | Tệp thực thi hợp nhất `agy-computer-use.exe` ([main.rs](crates/agy-server/src/main.rs)): MCP stdio server, `DesktopController`, Named Pipe daemon, CLI, Extension Hub &amp; Native Host. |
| [crates/agy-ffi/](crates/agy-ffi/) | Thư viện chia sẻ C ABI `agy_desktop.dll` (`cdylib`, [lib.rs](crates/agy-ffi/src/lib.rs)) giao tiếp Named Pipe bảo mật cùng tài khoản Windows. |
| [crates/agy-installer/](crates/agy-installer/) | Bộ cài đặt và cập nhật giao diện Win32 Per-Monitor DPI V2 1-click (`AGY-Computer-Use-Setup-x64.exe`, [main.rs](crates/agy-installer/src/main.rs)) có nhúng payload kiểm tra toàn vẹn `SHA-256`. |
| [extension/](extension/) | Tiện ích Chrome Manifest V3 kết nối ngầm không popup, cô lập debugger theo tab và tự động gom nhóm tab **`Antigravity`**. |
| [.agent/](.agent/) | Bộ quy tắc tự động định tuyến ([AGENTS.md](.agent/rules/AGENTS.md)), hướng dẫn kỹ năng ([SKILL.md](.agent/skills/agy-computer-use/SKILL.md)), subagent `computer-operator` và biểu tượng plugin. |
| [ffi/](ffi/) · [scripts/](scripts/) · [tests-parity/](tests-parity/) | Header C ABI [agy_desktop.h](ffi/agy_desktop.h), kịch bản đóng gói plugin [build-plugin.ps1](scripts/build-plugin.ps1), bộ kiểm thử đối chiếu hợp đồng chuẩn (Golden Contract &amp; FFI/E2E) và tài liệu kiến trúc hệ thống [ARCHITECTURE.md](ARCHITECTURE.md). |

## Tài liệu và Kiểm thử

<details>
<summary><strong>Danh mục 20 công cụ MCP cố định (13 Desktop + 7 Browser)</strong></summary>

| Công cụ | Vai trò chính |
| --- | --- |
| `desktop_windows` · `desktop_observe` · `desktop_find` | Liệt kê cửa sổ, đọc cây UIA gọn có diff trong RAM, tự phát hiện cửa sổ mù UIA (`uia_blind: true`) và tìm kiếm bỏ dấu tiếng Việt. |
| `desktop_read` · `desktop_query` · `desktop_capture` | Đọc văn bản UIA nhiều trang (`collect`), đọc **Local OCR `0` token ảnh** (`operation: "ocr"`), đợi chữ/sự kiện (`ocr_wait`, `watch`) và chụp ảnh đánh số Hybrid Set-of-Marks. |
| `desktop_act` · `desktop_batch` · `desktop_run` | Thực thi thao tác đơn (`click`, `click_ocr`, `click_mark`, `set_value`, `paste`, `select_text`, `drag`...), chuỗi lệnh kiểm tra trước hoặc kịch bản QuickJS-NG nhiều bước giữ `state`. |
| `desktop_system` · `desktop_session` · `desktop_context` · `desktop_help` | Mở/đóng ứng dụng, chia cửa sổ chuẩn DWM (`snap_left`, `snap_right`, `center_window`, `set_topmost`), clipboard, thông báo, quản lý phiên và nạp 11 tài liệu hướng dẫn (`agy://guides/*`). |
| `browser_session` · `browser_tabs` · `browser_dialog` | Gắn vào Chrome đang chạy (`existing`) qua Tab Group **`Antigravity`** hoặc mở Chrome/Edge riêng (`isolated` kèm profile bền vững), quản lý tab công việc độc lập (`claim_tab`, `mark_deliverable`), bàn giao 2FA (`handoff`) và xử lý hộp thoại JS. |
| `browser_read` · `browser_act` · `browser_wait` · `browser_capture` | Đọc snapshot DOM gọn (`b1, b2...`), đọc/click OCR trên `<canvas>` &amp; PDF (`ocr`, `click_ocr`), dán ảo `ClipboardEvent`, tự chờ SPA ổn định (`observe_after: "diff"`) và chụp đánh số trực quan. |

</details>

Toàn bộ dữ liệu quan sát, ảnh chụp tạm và mã tham chiếu chỉ nằm trong RAM, tự hủy khi kết thúc phiên và **không lưu bất kỳ tệp ảnh hay nhật ký màn hình nào ra đĩa**. Để biên dịch tối ưu và chạy toàn bộ bộ kiểm thử tự động:

```powershell
cargo clippy --workspace --all-targets -- -D warnings
cargo build --release --workspace
cargo test --workspace
cargo test --manifest-path tests-parity/Cargo.toml --test protocol_golden_parity
```

- [Engine Local Windows OCR (Rust)](crates/agy-win-vision/src/ocr.rs) · [Bộ hiển thị con trỏ &amp; viền 180Hz](crates/agy-win-vision/src/overlay.rs) · [Engine UIA3 STA COM](crates/agy-win-core/src/uia.rs)
- [Bộ điều khiển Chrome Direct CDP &amp; Tab Group](crates/agy-browser/src/controller.rs) · [QuickJS-NG Workflow Runtime](crates/agy-quickjs/src/runtime.rs) · [Tài liệu kiến trúc Pure Rust](ARCHITECTURE.md)
- [Quy tắc tự động kích hoạt trong Antigravity](.agent/rules/AGENTS.md) · [Tài liệu kỹ năng đầy đủ](.agent/skills/agy-computer-use/SKILL.md)

## Giấy phép

Dự án **AGY Computer Use** được phát hành theo **[Giấy phép MIT (MIT License)](LICENSE)** — Bản quyền © 2026 **Duc Nguyen** ([`@Ducnguyen141224`](https://github.com/Ducnguyen141224)).

| Quyền được cấp (Miễn phí) | Điều kiện duy nhất | Giới hạn trách nhiệm |
| --- | --- | --- |
| Sử dụng thương mại &amp; cá nhân · Sao chép · Sửa đổi mã nguồn · Phân phối &amp; đóng gói tích hợp (`sublicense`) | Giữ nguyên dòng thông báo bản quyền và nội dung giấy phép [LICENSE](LICENSE) trong các bản sao hoặc bản phân phối | Phần mềm được cung cấp *"nguyên trạng"* (`"AS IS"`), không kèm bảo đảm pháp lý; xem toàn văn tại [LICENSE](LICENSE) và ghi nhận thành phần nguồn mở tại [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md) |

<p align="center"><sub>AGY Computer Use · Plugin điều khiển Windows &amp; Chrome 100% Pure Rust cho Google Antigravity · Phát hành theo <a href="LICENSE">Giấy phép MIT</a></sub></p>
