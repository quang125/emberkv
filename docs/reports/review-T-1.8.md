# Review T-1.8

- **Commit:** `cad378b971ab10689814b4f5a8c55aabfe70e7a9`
- **Cổng chạy lại:** `cargo fmt --all -- --check`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo test --workspace` và `scripts/lint-core.sh` đều qua trên HEAD `910f5a2`, đã có các bản sửa phụ thuộc. Workspace có 219 test qua và 1 test sinh bảng key được bỏ qua mặc định.
- **Kết luận:** CHẶN

## Phát hiện

| # | Mức (CHẶN, NÊN SỬA, GHI CHÚ) | File:dòng | Vấn đề | Cách tái hiện |
|---|---|---|---|---|
| 1 | CHẶN | [harness.rs:104](crates/emberkv-sim/src/harness.rs:104) | `run_until_idle` có thể panic dù cả hàng I/O và hàng `WakeAt` đã rỗng. Sau vòng thứ 1.000.000, hàm panic trước khi kiểm tra lại hai hàng. Hợp đồng yêu cầu trả về khi hết việc. | Mở máy giả phát `WakeAt` ở 1 ns. Mỗi `tick` hẹn thêm 1 ns cho đến mốc 1.000.000 ns, rồi dừng hẹn. Gọi `run_until_idle`. Hàm panic ngay sau `tick` cuối. |
| 2 | NÊN SỬA | [runner.rs:414](crates/emberkv-sim/src/runner.rs:414) | Runner gọi `Action::digest` trước khi kiểm tra cửa sổ của `IoBuf::Shared`. Cùng một lệnh ghi có cửa sổ vượt bộ đệm gây panic ở bản debug và trả `Failure` nhãn `IO` ở bản release. | Cho `open` phát `Write` tại `SEG_BASE` với bộ đệm dài `BLOCK`, `start = BLOCK` và `len = BLOCK`. Chạy cùng test ở hai chế độ build. |
| 3 | NÊN SỬA | [runner.rs:1000](crates/emberkv-sim/src/runner.rs:1000) | Test đồng hồ hiện có không bắt được việc bỏ phần giây tròn khỏi `wall_s`. Bộ test cũng chưa bắt được việc bỏ gộp `WakeAt` trùng hoặc bỏ thực thi `Trim` hợp lệ. | Áp từng đột biến riêng rồi chạy `cargo test -p emberkv-sim`. Cả ba đều qua. Các phép thử bổ sung trên code gốc xác nhận hai `WakeAt` cùng mốc chỉ gọi một `tick`, `wall_s` cộng đủ giây tròn và quãng nhảy, và chuỗi `Write`, `Trim`, `Write` cùng khối được chấp nhận. |
| 4 | NÊN SỬA | [runner.rs:559](crates/emberkv-sim/src/runner.rs:559) | Test nhánh báo `INV-13` gọi `check_pair` trực tiếp. Bộ test hiện có vẫn qua nếu API công khai `check_seed` chỉ chạy seed một lần. | Thay thân `check_seed` bằng `run_seed(sc, seed).map(\|_\| ())` rồi chạy `cargo test -p emberkv-sim`. Trên code gốc, phép thử bổ sung với hai máy chỉ khác `Reply` ở bước 7 báo đúng `INV-13` tại bước 7. |

## Đã kiểm những gì

- **Nghiệm thu 1, 2 và 8.** Đối chiếu dãy việc theo seed, chữ ký PUT little-endian, `req_id`, đóng và mở lại kết nối, tra tên và kịch bản mặc định. Chạy lại test sinh bảng key. Bảng sinh ra khớp cả 8 bộ ba của mỗi nhóm.
- **Nghiệm thu 3, 4 và 5.** Test tích hợp qua với seed 0–19, digest lặp lại đúng và seed 0 khác seed 1. Chạy thêm `check_seed` cho seed 0–199. Kiểm thứ tự tách RNG, chờ `Ready`, giới hạn chờ cuối lượt, metadata của `Failure`, 50 sự kiện cuối và các nhãn `INV-10`, `INV-22`, `IO`, `FATAL`. Máy giả trả lời trùng hoặc trả lời cho `req_id` chưa gửi đều bị báo `INV-22`.
- **Nghiệm thu 6 và 7.** Kiểm thứ tự I/O của `Harness`, `Write` rồi `Sync` trước `OK`, CRC32C và đệm 0 của log, đuôi log, `ERR_FULL`, TTL, hàng chờ, `ConnClosed` và `Shutdown`. Với `lose_pct = 100`, ghi chưa `SyncDone` mất khi crash và ghi đã `SyncDone` còn trên đĩa.
- **Độ nhạy và R4.** Test bắt được 5 trong 9 đột biến độc lập, gồm đổi giới hạn trace thành 51, đảo hai luồng RNG, đổi một key va chạm, lặp `req_id` và bỏ hoàn tất `Sync` trên đĩa. Đọc D-21 từ commit `97fa663` và soát bằng mắt các đường gọi của `emberkv-core`, kể cả qua suy luận kiểu và macro. Diff T-1.8 chỉ chạm `emberkv-sim`. Mọi thử nghiệm nằm trong `/tmp`, worktree vẫn sạch.

## Chưa kiểm được

- `scripts/check.sh` và `scripts/sim.sh` chưa có trên nhánh. Dải 200 seed được chạy trực tiếp qua API.
- Bắt panic và xuất nhãn `PANIC` qua CLI thuộc T-1.10.