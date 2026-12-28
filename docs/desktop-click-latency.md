# Đo độ trễ click trên Windows

Chạy riêng bài đo trên desktop đang mở khóa. Bài đo dùng chuột thật trong cửa sổ Win32 thử nghiệm. Di chuyển chuột giữa các lần nhấn có thể làm chuỗi bấm bị hủy.

```powershell
cargo test --locked --manifest-path tests-parity/Cargo.toml --test wincore_browser_golden_parity desktop_click_latency -- --ignored --nocapture
```

Bài đo lấy thời gian từ lúc gọi `WinCoreService::dispatch("act", ...)` đến khi hàm trả về. Việc tìm lại nút bằng UIA nằm ngoài khoảng đo. Mỗi chế độ bỏ mẫu đầu, sau đó lấy trung vị 12 lần bấm cùng một nút. Cửa sổ đổi tiêu đề sau mỗi click. Bài đo kiểm tra số thông điệp nhấn chuột và số lệnh do nút phát ra.

| Chế độ | 1.6.1 tại 0345ce5 | Bản tối ưu cục bộ |
| --- | ---: | ---: |
| Click | 63,89 ms | 16,24 ms |
| Click và đọc snapshot | 195,47 ms | 90,17 ms |

Đây là hai lần chạy thành công trên cùng máy với cấu hình `cargo test`. Trong một lần kiểm tra khác, bộ bảo vệ phát hiện con trỏ đổi vị trí giữa chuỗi ba lần bấm và đã dừng chuỗi. Chưa xác định nguồn di chuyển. Bài đo không bao gồm thời gian mô hình suy luận, MCP, Chrome hay di chuyển qua khoảng cách lớn.

## Cách triển khai

- Luồng vẽ xác nhận đã ngừng điều khiển chuột hệ thống. AGY kiểm tra lại cửa sổ và điểm bấm rồi gửi cặp nhấn/nhả bằng một lần gọi `SendInput`. Khi gửi dở, AGY nhả nút và báo trạng thái chưa xác định để tránh lặp lại bằng UIA.
- Khi cần đọc lại UI, AGY có thể kết thúc chờ sau hai lần quan sát ổn định kể từ khi phát hiện thay đổi. Nếu chỉ đổi focus giữa các phần tử, AGY tiếp tục chờ theo giới hạn mặc định. Giá trị `settle_ms` do người gọi chỉ định được ưu tiên.
- Với nhãn OCR thiếu tọa độ, AGY truy vấn dữ liệu gốc trong bộ nhớ của VisionEngine.

## Đối chiếu Sky trên Windows

REA 6.3.0 phân tích gói `@oai/sky` 0.8.8 trong OpenAI.Codex 26.1218.6710.0. Mã bằng chứng là `ev_1b85b1b390450b9eb3e807a24160676be3735f3f75608a7eb8dffa52e9685aeb`. Lớp JavaScript chuyển yêu cầu bấm theo tọa độ hoặc phần tử cho helper.

Phân tích toàn bộ helper qua REA hết thời gian. Ghidra 12.1.4 dịch riêng 13 hàm native trên bản sao có SHA-256 `84ae85fd5da0bb6612bf8ce8ce54dc361c4d6728c0aec3e5d9c3e812292c195e`. Trong hàm tại VA `0x1401f7960`, một nhánh có hai lệnh `Sleep(16)` trước khi nhấn và trước khi nhả. Đã đối chiếu bảng cờ chuột tại `0x140fc6b78` và `0x140fc6b84` với mã máy. Đây là bằng chứng tĩnh của một nhánh. Chưa đo độ trễ thực tế của ChatGPT hoặc xác minh tên Skydive cho gói này.
