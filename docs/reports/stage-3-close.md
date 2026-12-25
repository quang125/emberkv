# Đóng chặng 3

- **Commit cuối:** `d2cb99d` (trước commit `stage-3: close`)
- **Ngày:** 2026-12-25

## Việc
| Việc | Commit | Review |
|---|---|---|
| T-3.1 | `b8b2040` | ĐẠT ở lần 1 |
| T-3.2 | `78cc7e6` | ĐẠT ở lần 1 |
| T-3.3 | `3701bb6` | ĐẠT ở lần 1 |
| T-3.4 | `2eaf176` | ĐẠT ở lần 1 |
| T-3.5 | `a482b05` | ĐẠT ở lần 1 |
| T-3.6 | `9e3ee8f` | không cần |
| BUG-1, D-24 | `64f05c0` | ĐẠT (chung báo cáo review-T-3.5.md) |
| D-25 | `1a2906a` | ĐẠT (chung báo cáo review-T-3.5.md) |

## Cổng
Mô phỏng đủ chạy ở `9e3ee8f`. Từ đó tới `d2cb99d`, `emberkv-core` không đổi; thay đổi nằm ở bộ mô phỏng (phép kiểm superblock) và tài liệu, và được chạy lại với 3 000 seed `durable-basic` (`PASS 3000`).

| Cổng | Lệnh | Kết quả (dòng cuối của lệnh) |
|---|---|---|
| Kiểm nhanh | `scripts/check.sh` | `CHECK OK` |
| Mô phỏng đủ | `scripts/sim.sh full` (`100000 durable-basic`, `20000 cache-ram`) | `SIM OK 120000` |
| Lỗi cấy | `scripts/mutants.sh all` (gồm `T-3.5` 6/6) | `MUTANTS OK 10/10` |
| Review T-3.1 đến T-3.5 | báo cáo review | ĐẠT |

## Phép đo
Chặng 3 không có giả thuyết cần đo.

## Lệch so với tài liệu
- D-24: `crc` của bản ghi phủ thêm 8 byte thấp của `store_id`. Đây là thay đổi định dạng trên đĩa so với gói tài liệu ban đầu (`formats.md` mục 6). Phiên bản superblock và bản ghi giữ là 1 vì chưa có kho nào ngoài test. Người điều phối duyệt theo uỷ quyền; cần người xem lại.
- D-25: khi chạy lại D0 mà thấy bằng chứng dữ liệu bền bị thiếu thì `Fatal`, thay vì coi là cuối log. Còn khoảng 3% số lần lật một bit ngẫu nhiên vẫn mất dữ liệu mà không báo (hỏng ở một, hai lần commit cuối, hoặc khi mọi commit sau đó kết thúc đúng đầu khối). Kho hỏng giữa log thì không mở được, và chưa có công cụ cắt log có chủ ý.
- Ảnh của dòng CKPT không tính vào `ram_segs` (`architecture.md` mục 8.1); Hợp đồng T-3.1 đã sửa theo.
- PUT bền gặp chỉ mục đầy lúc cài đặt là `Fatal`, không trả lời (D-22 đã ghi thêm).
- `durable-basic`: 20% số seed dùng kho 24 segment, 15% số seed gửi 90% lệnh bền, để `ERR_FULL` vì hết SSD và vì hết RAM đều xảy ra. Tối đa 1 024 key mỗi nhóm.

## Bug của chặng
| Bug | Trạng thái | Bất biến |
|---|---|---|
| BUG-1: byte trong value của client được nhận là bản ghi khi mở kho | ĐÃ SỬA (D-24) | INV-1, INV-6 |

## File lõi nên đọc lại
- `crates/emberkv-core/src/commit.rs`: thứ tự ghi, sync, và đệm của mỗi lô.
- `crates/emberkv-core/src/recover.rs`: luật chạy lại, phép kiểm D-25, thứ tự superblock, `Ready`, `Trim`.
- `crates/emberkv-core/src/ops.rs`: đường lệnh bền, khoá key và hàng đợi.
- `docs/bugs/BUG-1.md` và D-24, D-25 trong `docs/decisions.md`.

## Điều mang sang chặng sau
- Lệnh `format` của server (chặng 5) phải lấy `store_id` từ nguồn ngẫu nhiên của hệ điều hành, độc lập với `hash_seed`.
- Kịch bản dòng lệnh không chứng minh có lệnh bền nào được xác nhận: một shard trả `ERR_FULL` cho mọi lệnh vẫn qua `emberkv-sim`. Chỉ `cargo test` (`every_element_of_durable_basic_happens`) bắt được.
- Mọi ảnh D0 nằm trong RAM; kho mở lại với `ram_segs` nhỏ hơn số segment D0 là `Fatal`. Chặng 4 gỡ giới hạn này.
- Người xác nhận đóng chặng: người dùng uỷ quyền đóng chặng không cần chờ; người dùng đọc lại báo cáo này sau.
