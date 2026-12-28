# Giảm số lượt gọi MCP khi dùng Chrome

Khi đã biết các bước cần thực hiện và chưa mở phiên, gọi `desktop_run` một lần với các đối số sau.

```json
{
  "browser_once": "existing",
  "code": "const t = browser.openTab('https://example.com'); const page = t.text({max_chars: 1500}); return {title: page.title, text: page.text};"
}
```

Host mở Chrome theo cơ chế `browser_session start`, giới hạn QuickJS trong phạm vi trình duyệt và kết thúc phiên cả khi script báo lỗi. Biến `state` của phiên tạm không được giữ lại. Ngân sách `timeout_ms` áp dụng cho script, còn kết nối và dọn phiên có thời gian xử lý riêng. Chỉ dùng `isolated_headless` khi người dùng yêu cầu trình duyệt tách biệt.

Nếu đã có phiên, bỏ `browser_once` để tiếp tục dùng phiên đó. Chế độ tạm từ chối chiếm phiên đang mở. Khi cần chọn tài khoản, đăng nhập, bàn giao hoặc hỏi người dùng giữa các bước, dùng phiên thủ công. Không chạy lại thao tác chưa rõ kết quả.

## Kiểm tra tốc độ

```powershell
cargo test --locked -p agy-browser --test browser_parity chrome_action_latency -- --ignored --nocapture
```

Bài đo chạy Chrome riêng có cửa sổ với trang kiểm thử trên máy. Nó mô phỏng phản hồi của lớp hiển thị con trỏ để kích hoạt cuộn mượt và đo riêng bộ điều khiển. Sau từng lệnh, bài đo kiểm tra trạng thái ô chọn hoặc vị trí cuộn. Mỗi nhóm bỏ lần đầu rồi lấy trung vị 10 mẫu. Thời gian đọc lại để kiểm tra nằm ngoài số đo.

| Thao tác | Bản trước | Bản mới, ba lượt chạy |
| --- | ---: | ---: |
| Bấm ô chọn | 69,60 ms | 36,04–38,78 ms |
| Cuộn 650 px | 149,58 ms | 90,08–90,59 ms |

Bản mới giữ bước kiểm tra bổ sung khi trang vừa tải. Khi trang đã ổn định, bước hiển thị con trỏ bỏ lần chờ trùng, còn bước gửi thao tác vẫn kiểm tra vị trí, kích thước và trạng thái phần tử. Các số đo trên không bao gồm độ trễ mô hình, mạng hay thời gian vẽ con trỏ thật.
