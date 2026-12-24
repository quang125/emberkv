# Mẫu tài liệu

Chép mẫu, điền vào, không đổi tên các mục.

## Mẫu việc (trong spec chặng)

```
### T-N.x <tên việc>

- **Mục tiêu:** một câu.
- **Đọc trước:** các mục tài liệu, ví dụ `formats.md` mục 3, `architecture.md` mục 6.
- **Chạm file:** danh sách file hoặc thư mục. Ngoài danh sách này và ngoài danh sách "Luôn thuộc phạm vi" ở `AGENTS.md` là ngoài phạm vi.
- **Hợp đồng:** kiểu dữ liệu và chữ ký hàm công khai mà việc phải tạo ra.
- **Nghiệm thu:** danh sách đánh số. Mỗi dòng là một điều kiểm được bằng test hoặc bằng lệnh.
- **Bất biến liên quan:** INV-a, INV-b.
- **Review:** bắt buộc | không cần.
- **Phụ thuộc:** các việc phải xong trước.
```

## Mẫu spec chặng

```
# Chặng N: <tên>

Trạng thái spec: NHÁP | ĐÃ DUYỆT

## Mục tiêu
Một đoạn: sau chặng này có gì chạy được mà trước đó chưa có.

## Phạm vi
- Làm: ...
- Không làm: ...

## Việc
(các việc theo mẫu việc)

## Cổng chặng
- `scripts/check.sh` in `CHECK OK`.
- `scripts/sim.sh full` qua với các dòng dưới.
- sim-full: <số seed> <kịch bản>
- `scripts/mutants.sh <T-N.x>` in `MUTANTS OK <n>/<n>` (nếu chặng có lỗi cấy).
- Phép đo Hn đã chạy và có trong báo cáo đóng chặng (ngưỡng ...).
- Review <các việc ghi "bắt buộc"> đạt.

## Rủi ro và điều cần người quyết
```

## Mẫu quyết định

```
## D-n: <tiêu đề>

- **Trạng thái:** ĐỀ XUẤT | ĐÃ DUYỆT | BÁC
- **Ngày:** YYYY-MM-DD
- **Bối cảnh:** điều gì buộc phải chọn.
- **Phương án:** A, B, ... (có cả "giữ nguyên").
- **Chọn:** phương án nào và vì sao.
- **Cái giá:** điều mất đi khi chọn như vậy.
- **Ảnh hưởng:** tài liệu, bất biến, việc bị đổi.
```

D-1 đến D-19 được viết gọn lúc lập gói. Quyết định mới phải đủ mọi trường.

## Mẫu bug

```
# BUG-n: <tiêu đề>

- **Trạng thái:** MỞ | ĐÃ SỬA
- **Mức:** CHẶN | THƯỜNG
- **Phát hiện bởi:** mô phỏng (seed ...) | test | người
- **Hiện tượng:** điều quan sát được.
- **Tái hiện:** lệnh hoặc tên test.
- **Bất biến bị vi phạm:** INV-n.
- **Nguyên nhân gốc:** vì sao xảy ra, không chỉ ở đâu.
- **Cách sửa:** tóm tắt. Commit sửa mang tiền tố `BUG-n:`.
- **Test hồi quy:** tên test hoặc dòng trong regressions.txt.
```

## Mẫu báo cáo review

```
# Review T-N.x

- **Commit:** <hash, tìm bằng `git log --oneline --grep='^T-N.x:'`>
- **Cổng chạy lại:** check.sh: qua | trượt. sim quick: qua | trượt.
- **Kết luận:** ĐẠT | CHẶN

## Phát hiện
| # | Mức (CHẶN, NÊN SỬA, GHI CHÚ) | File:dòng | Vấn đề | Cách tái hiện |
|---|---|---|---|---|

## Đã kiểm những gì
Danh sách ngắn: bất biến nào, đường chạy nào, tiêu chí nghiệm thu nào.

## Chưa kiểm được
Điều gì nằm ngoài khả năng kiểm của phiên này.
```

Lần review lại ghi tiếp vào cuối cùng file đó, dưới tiêu đề `## Review lại lần <k>`, với cùng các trường. Nó chỉ soát các commit có sau lần review trước.

## Mẫu báo cáo đóng chặng

```
# Đóng chặng N

- **Commit cuối:** <hash>
- **Ngày:** YYYY-MM-DD

## Việc
| Việc | Commit | Review |
|---|---|---|

## Cổng
| Cổng | Lệnh | Kết quả (dòng cuối của lệnh) |
|---|---|---|

## Phép đo
| Giả thuyết | Ngưỡng | Đo được | Máy và cấu hình | Kết quả | Quyết định của người |
|---|---|---|---|---|---|

Cột "Kết quả" nhận một trong ba giá trị: `ĐẠT`, `TRƯỢT`, `CHƯA KẾT LUẬN` (kèm lý do). Cột cuối: chấp nhận, hoặc số `D-n` được mở.

## Lệch so với tài liệu
Mỗi dòng: chỗ lệch, D-n tương ứng. Chỗ lệch chưa có D-n phải được xử lý trước khi đóng.

## Bug của chặng
| Bug | Trạng thái | Bất biến |
|---|---|---|

## File lõi nên đọc lại
Tối đa 5 file. Mỗi file một câu về điều cần hiểu.

## Điều mang sang chặng sau
```
