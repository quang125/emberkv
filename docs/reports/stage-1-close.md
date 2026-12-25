# Đóng chặng 1

- **Commit cuối:** `3d68aa3` (trước commit `stage-1: close`)
- **Ngày:** 2026-12-25

## Việc
| Việc | Commit | Review |
|---|---|---|
| T-1.1 | `191f89f` | ĐẠT ở lần 1 |
| T-1.2 | `4764d96` | không cần |
| T-1.3 | `e3c9d20` | không cần |
| T-1.4 | `3faa672` | không cần |
| T-1.5 | `462841c` | không cần |
| T-1.6 | `fcdcbfd` | ĐẠT ở lần 3 |
| T-1.7 | `1728915` | ĐẠT ở lần 5 |
| T-1.8 | `6761af6` | ĐẠT ở lần 3 |
| T-1.9 | `3ed8f57` | ĐẠT ở lần 2 |
| T-1.10 | `a6e474e` | không cần |
| Code theo bản cập nhật tài liệu v6 | `9410845`, `06296b6` | ĐẠT (`docs/reports/review-docs-v6.md`) |

## Cổng
| Cổng | Lệnh | Kết quả (dòng cuối của lệnh) |
|---|---|---|
| Kiểm nhanh | `scripts/check.sh` | `CHECK OK` |
| Mô phỏng nhanh | `scripts/sim.sh quick` | `SIM OK 200` |
| Mô phỏng đủ | `scripts/sim.sh full` (`sim-full: 2000 toy`) | `SIM OK 2000` |
| Lỗi cấy `StaleRead` | `emberkv-sim --seeds 0..200 --scenario toy-StaleRead` | mã 1, seed 0, INV-3 |
| Lỗi cấy `WrongKey` | như trên, `toy-WrongKey` | mã 1, seed 0, INV-2 |
| Lỗi cấy `AckBeforeSync` | như trên, `toy-AckBeforeSync` | mã 1, seed 0, INV-1 |
| Lỗi cấy `IgnoreTtl` | như trên, `toy-IgnoreTtl` | mã 1, seed 0, INV-5 |
| Lỗi cấy `NonDeterministic` | như trên, `toy-NonDeterministic` | mã 1, seed 0, INV-13 |
| Self-test lint | `scripts/lint-core.sh --self-test` | `LINT SELF-TEST OK` |

## Phép đo
Chặng 1 không có giả thuyết cần đo. Tốc độ: 200 seed `toy`, mỗi seed chạy hai lần, mất 15 giây trên một lõi, tức khoảng 0,08 giây mỗi seed (ngưỡng ở `sim.md` mục 7 là 2 giây).

## Lệch so với tài liệu
- T-1.7 đi qua 5 lượt review, 4 lần sửa, vượt quy tắc dừng sau 3 lần sửa ở PROCESS.md. Không có người duyệt trong phiên chạy xuyên đêm nên người điều phối cho làm tiếp. Mục này nằm trong danh sách cho người xem lại.
- Spec T-1.9 và `sim.md` mục 6.6 được bổ sung trong lúc làm, theo review T-1.9 lần 2: kho đồ chơi ghi 0 phần sau đuôi log trước khi `Ready`; bước mở kho và bước gửi GET quan sát không tính vào ngân sách cuối lần chạy, mỗi lần mở có giới hạn riêng `OPEN_STEPS`. Người điều phối duyệt theo uỷ quyền.
- T-1.9 sửa một unit test trong `workload.rs`, ngoài "Chạm file": `toy` có 20% lệnh PUT mang TTL nên assert cũ không còn đúng.
- `toy` chạy 7 000 bước mỗi seed. Mỗi GET quan sát sau khi mở lại là một bước, nên 3 000 bước như trước làm số crash rơi vào lúc có lần ghi bền đang chờ giảm hơn một nửa.
- `emberkv-sim` có cờ ẩn `--worker` cho tiến trình con của `--jobs`; cờ này không có trong phần hướng dẫn dùng.

## Bug của chặng
| Bug | Trạng thái | Bất biến |
|---|---|---|
| (không có) | | |

## File lõi nên đọc lại
- `crates/emberkv-sim/src/model.rs`: mô hình tham chiếu, tập ứng viên và cách chốt theo quan sát. Mô hình sai thì mọi cổng sau đó vô nghĩa.
- `crates/emberkv-sim/src/checker.rs`: ghép trả lời với request, chu kỳ kiểm nhanh và kiểm đầy đủ.
- `crates/emberkv-sim/src/runner.rs`: thứ tự xử lý từng hành động, crash, mở lại và so tính tất định.
- `crates/emberkv-sim/src/disk.rs`: số phận của lần ghi chưa bền khi crash.

## Điều mang sang chặng sau
- T-2.6 thêm máy `Shard` vào bộ mô phỏng thì phải mở rộng cả `locate_panic` trong `cli.rs`; nếu không, lỗi hoảng loạn được báo mà không có số bước.
- Giới hạn đã chấp nhận của mô hình: khi hai lệnh ghi cùng chờ và một NOT_FOUND giải thích được bằng cả hai, mô hình không chốt lệnh nào (chú thích trong `model.rs`).
- Ngân sách chờ trả lời cuối lần chạy vẫn tính các bước chờ GET quan sát (review T-1.9 lần 2, phát hiện 4); cần nhớ khi thêm kịch bản đọc nguội có nhiều key.
- Các nhánh việc của chặng 2 đã được làm song song và đã rebase lên `stage/1`.
- Người xác nhận đóng chặng: người dùng uỷ quyền đóng chặng không cần chờ; người dùng đọc lại báo cáo này sau.
