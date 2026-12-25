# Lộ trình

Mười chặng, đánh số 0 đến 9. Mỗi chặng kết thúc bằng một thứ chạy được và một cổng. Chặng sau không mở khi chặng trước chưa đóng.

## 1. Các chặng

| Chặng | Tên | Sau chặng này có gì | Cổng chính | Đo |
|---|---|---|---|---|
| 0 | Môi trường và khung repo | Workspace rỗng build được, các script cổng chạy được | `check.sh` qua | |
| 1 | Nền tất định | Bộ đệm, băm, kiểu cơ sở, bộ mô phỏng bắt được kho cố ý sai | 5 lỗi cấy vào đều bị bắt | |
| 2 | Shard RAM cho nhóm cache | Một server cache thuần RAM, nói chuyện qua mạng | 20 000 seed `cache-ram` | H1 |
| 3 | Log bền D0 | Nhóm bền sống sót qua crash (trong mô phỏng) | 100 000 seed `durable-basic` | |
| 4 | Đường đọc SSD và đĩa thật | Dữ liệu lớn hơn RAM; chạy trên file thật | 100 000 seed `cold-read`; thử `kill -9` | |
| 5 | Dòng cache trên SSD | Cache tràn xuống SSD, hết hạn bỏ nguyên segment | 100 000 seed `cache-ssd` | H2, H3 |
| 6 | Checkpoint, khôi phục nhanh, tắt êm | Khôi phục nhanh; khởi động ấm | 100 000 seed `ckpt` | H8 |
| 7 | Bộ dọn nhóm bền | Chỗ của nhóm bền được thu hồi | 200 000 seed `all`; chạy 24 giờ | H4 |
| 8 | Nhiều shard | Mỗi lõi một shard, client định tuyến | Test tích hợp nhiều shard | H7 |
| 9 | Chiến dịch đo | Báo cáo so với các hệ khác | Báo cáo kèm cấu hình | H5, H6 |

Định nghĩa và ngưỡng của `H1` đến `H8`: `design.md` mục 6. Một giả thuyết trượt hoặc chưa kết luận được không chặn việc đóng chặng; cách ghi nhận nằm ở `process/PROCESS.md` mục 5.

Cột "Cổng chính" chỉ nêu con số chính. Danh sách đầy đủ nằm ở mục "Cổng chặng" của từng spec.

## 2. Mức chi tiết của spec

| Chặng | Spec trong gói ban đầu |
|---|---|
| 0 đến 3 | Đầy đủ: từng việc có file, hợp đồng, test |
| 4 đến 9 | Mỗi việc có mục tiêu, mục tài liệu cần đọc và tiêu chí nghiệm thu. File và chữ ký hàm được agent viết vào spec lúc mở chặng và người duyệt (`process/PROCESS.md` mục 5) |

Lý do: sau bốn chặng đầu (0 đến 3), code thật sẽ khác đi so với hình dung ban đầu. Viết chữ ký hàm cho chặng 7 ngay từ bây giờ là viết thứ chắc chắn phải sửa.

## 3. Việc của người ở mỗi chặng

| Lúc | Việc | Thời lượng ước chừng |
|---|---|---|
| Mở chặng | Đọc spec chặng, trả lời câu hỏi của agent, duyệt | Một buổi đọc |
| Trong chặng | Trả lời khi agent dừng lại hỏi; duyệt `D-n` | Vài phút mỗi lần |
| Đóng chặng | Đọc báo cáo đóng chặng và tối đa 5 file lõi; dùng prompt P8 để được giảng lại | Một đến hai buổi |

## 4. Máy cần cho từng chặng

| Chặng | Máy |
|---|---|
| 0 đến 3 | WSL2 hoặc Linux bất kỳ. Không cần SSD riêng |
| 4 đến 8 | Chạy được trên WSL2 để phát triển. Phép đo H2, H3, H4, H7, H8 nên chạy trên Linux trực tiếp trên máy |
| 9 | Bắt buộc Linux trực tiếp trên máy, có một ổ hoặc một phân vùng SSD dành riêng |

Các phép đo từ chặng 4 đến 8 nên chạy trên Linux trực tiếp; ở chặng 9 là bắt buộc.

## 5. Việc để sau

Không thuộc chặng nào. Chỉ làm khi mười chặng trên đã đóng, và mỗi việc cần một `D-n` để đưa vào.

- Chỉ mục nguội trên SSD cho bản ghi nhỏ.
- Lệnh đọc-sửa-ghi (tăng số, so rồi đổi).
- Cổng tương thích RESP để mượn công cụ đo của Redis.
- Nhân bản bằng Raft.
- Dòng ghi theo FDP trên ổ có hỗ trợ.
- Gộp các lần đọc nguội trùng key.
- Chia lớp TTL trong RAM.
- Checkpoint chỉ ghi trang đã đổi.
- Sửa tại chỗ trong RAM cho bản ghi cache cùng cỡ.
- Gộp fsync giữa các shard trên ổ phổ thông.

## 6. Nhật ký đóng chặng

Agent thêm một dòng mỗi khi một chặng đóng.

| Chặng | Ngày đóng | Thẻ git | Báo cáo |
|---|---|---|---|
| 0 | 2026-12-25 | `stage-0` | `docs/reports/stage-0-close.md` |
| 1 | 2026-12-25 | `stage-1` | `docs/reports/stage-1-close.md` |
| 2 | 2026-12-25 | `stage-2` | `docs/reports/stage-2-close.md` |
| 3 | 2026-12-25 | `stage-3` | `docs/reports/stage-3-close.md` |
