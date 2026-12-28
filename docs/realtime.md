# AGY Computer Use 2.0

## Chọn cách đọc

| Nhu cầu | Cách dùng |
| --- | --- |
| Nội dung ngắn của trang Chrome đang điều khiển | Dùng t.live() để lấy tối đa 1.800 đơn vị UTF-16 đầu tiên, hoặc t.live({tail:true}) để lấy phần cuối. |
| Danh sách có nội dung mới khi cuộn | Dùng t.collect({scrolls:2,contains:'từ khóa',max_chars:1800}) để lọc và gộp các dòng trong một lượt QuickJS. |
| Tìm nút và ô nhập | Dùng t.tree() hoặc một locator duy nhất. Dùng t.wait để xác nhận trạng thái cụ thể. |
| Cần URL, tiêu đề, văn bản nguyên định dạng hơn, iframe hoặc một vùng cụ thể | Dùng t.text hoặc t.snapshot với phạm vi phù hợp. |
| Ứng dụng Windows | Dùng app.observe({diff:true}) trong phiên có trạng thái, app.waitFor để chờ điều kiện. Dùng OCR cục bộ khi cây UIA thiếu nội dung. |

Hàm live hoạt động trên văn bản hiển thị của tài liệu chính. Nó bỏ dòng trống và khoảng trắng đầu cuối dòng. Giới hạn được áp trước khi chuẩn hóa. Trường truncated cho biết phần nội dung đang xem bị giới hạn. Đổi max_chars hoặc tail sẽ làm mới mốc so sánh.

## Theo dõi một thay đổi

Đoạn mã sau minh họa phần thân desktop_run trên một tab công việc đã được chọn. Thay tabId và selector bằng dữ liệu lấy từ trang. Với một tác vụ độc lập, có thể dùng browser_once đặt thành existing và browser.openTab(url) thay cho bindTab.

~~~js
const t = browser.bindTab(tabId);
const before = t.live();
t.click('#update');
const next = t.live({after:before.revision, wait_ms:1500});
return {kind:next.kind, changed:next.lines ?? next.text, elapsed_ms:next.elapsed_ms};
~~~

Mỗi tab giữ một bản văn bản giới hạn trong RAM. Không có after thì trả full và tạo mốc mới. Khi có after trùng mốc, trình duyệt kiểm tra ngay và có thể đợi thay đổi DOM tối đa wait_ms (0–5.000 ms, mặc định 0). Kết quả có thể là full, delta hoặc unchanged. Delta có chỉ số dòng at tính từ 0, số dòng cần bỏ remove và các dòng thay thế lines. Khi mốc cũ hết hiệu lực, kết quả có reset và toàn bộ phần văn bản trong phạm vi yêu cầu. Hãy dùng revision mới nhất. Gọi qua MCP trực tiếp bằng browser_read với operation đặt thành live và tab_id.

Việc phát hiện thay đổi không xác nhận ngay tác vụ thành công. Kiểm tra đúng nội dung đích trước khi tiếp tục. Khi trạng thái gửi không rõ, đọc lại và tránh tự động bấm lần hai. Esc vẫn là đường dừng khẩn cấp. Không giữ luồng thu màn hình hoặc mic chạy nền.

## Tiếp tục sau khi nhấn Esc

Chỉ cần nhấn Esc một lần để dừng. Trạng thái dừng vẫn được giữ sau khi bạn nhả phím. Nếu gọi lại `desktop_run` khi đang dừng, plugin trả `USER_STOPPED` và không gửi thao tác.

Khi bạn muốn tiếp tục tác vụ vừa dừng, hãy nhắn “tiếp tục” hoặc “lại đi”. Từ bản 2.0.1, hướng dẫn cho Antigravity yêu cầu AI gọi trực tiếp `desktop_system` với `{"operation":"control_resume"}` một lần, kiểm tra `paused=false` rồi đọc lại trạng thái hiện tại. AI chỉ làm phần còn lại và tránh lặp thao tác chưa rõ kết quả. Câu hỏi về trạng thái không cho phép tiếp tục.

## Thu thập nội dung trong một lượt

collect đọc văn bản và trả các dòng duy nhất theo thứ tự gặp, gồm cả những dòng có thể biến mất ở lượt sau. Trường contains lọc theo từ khóa có hỗ trợ tiếng Việt không dấu. Mặc định không cuộn. Khi chỉ định cuộn, hàm theo dõi phần cuối 12.000 đơn vị UTF-16 của tài liệu, cuộn tối đa 6 lần và chờ mỗi lần tối đa 280 ms theo mặc định. Đặt wait_ms cao hơn với trang nạp chậm. Nội dung ở đầu trang rất dài có thể nằm ngoài phạm vi. Không dùng cách này khi cần số lần lặp chính xác hoặc dữ liệu toàn bộ trang.

## Đo lường

Trong desktop_run, elapsed_ms đo thời gian chạy workflow, metrics.browser_ms cộng thời gian gọi bộ điều khiển trình duyệt, native_response_characters đếm dữ liệu nội bộ. Các số này không bao gồm toàn bộ thời gian mô hình suy luận. Kích thước JSON chỉ là chỉ báo cho chi phí ngữ cảnh. Không có phép quy đổi cố định từ byte sang token.

~~~powershell
cargo test --locked -p agy-browser --test browser_parity live_text_deltas -- --nocapture
cargo test --locked -p agy-browser --test browser_parity chrome_action_latency -- --ignored --nocapture
~~~

## Kết quả thử cục bộ ngày 28/12/2026

Các lần đo dùng Chrome trên máy Windows này. Mỗi nhóm thao tác bỏ mẫu khởi động và lấy trung vị 10 mẫu. Kịch bản chrome_action_latency mô phỏng phản hồi của lớp hiển thị con trỏ và kiểm tra trạng thái sau từng lần bấm hoặc cuộn. Không tính lượt đọc kiểm tra vào thời gian thao tác.

| Phép đo | Trước thay đổi | 2.0 |
| --- | ---: | ---: |
| Bấm ô chọn | 43,70 ms | 27,43 ms |
| Cuộn 650 px | 94,03 ms | 38,30 ms |

Trên trang thử Chrome headless, phản hồi JSON live ban đầu có 374 byte, lần không đổi 82 byte và lần thay đổi 241 byte. Đây là kích thước dữ liệu, không phải số token. Trang đổi văn bản sau 800 ms và lần chờ sự kiện trả về sau 823 ms.

Trong ứng dụng Antigravity, Gemini Hydrogen Medium mở một trang thử cục bộ trên Chrome hiện có. Trang sinh mã ngẫu nhiên theo lượt, hiển thị mã sau 420 ms kể từ khi bấm và thêm hai dòng khi cuộn. Nhật ký trang xác nhận hai lượt trả đúng mã và cả hai dòng. Lượt có hướng dẫn chọn API mất 51 giây, gồm cả lúc chọn hồ sơ, trong đó QuickJS chạy 1.420 ms. Lượt dùng yêu cầu tự nhiên tiếp theo trong cùng cuộc trò chuyện mất 5 giây, trong đó QuickJS chạy 943 ms qua 10 bước. Sau khi chuyển cả cầu nối Chrome sang bản release, lượt kiểm tra trực tiếp qua MCP mất 1.203 ms tính cả mở và đóng phiên, trong đó QuickJS chạy 968 ms. Tốc độ trên trang thực tế còn phụ thuộc vào mạng, nội dung và mô hình.

Các kiểm thử giao thức và thay đổi DOM đã qua. Kiểm thử Windows test_clipboard_roundtrip_and_nondestructive_paste_sequence_guard còn báo CLIPBOARD_FORMAT khi đọc lại Unicode trên cả tệp kiểm thử trước nâng cấp lẫn bản 2.0.
