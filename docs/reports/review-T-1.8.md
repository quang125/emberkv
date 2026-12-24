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
## Review lại lần 2

- **Commit:** `b1aba590f5e23121369e134ab5f2e4b275a53d0f` (`T-1.8: fix review run_until_idle rechecks queues after the bound, window check before digest, tests for wall seconds, WakeAt merging, Trim and check_seed`)
- **Cổng chạy lại:** `cargo fmt --all -- --check` qua. `cargo clippy --workspace --all-targets -- -D warnings` qua. `cargo test --workspace` qua 229 test, bỏ qua 1 test sinh bảng key theo mặc định. `scripts/lint-core.sh` qua với `LINT OK`.
- **Kết luận:** CHẶN

### Phát hiện

| # | Mức (CHẶN, NÊN SỬA, GHI CHÚ) | File:dòng | Vấn đề | Cách tái hiện |
|---|---|---|---|---|
| 1 | CHẶN | [harness.rs:104](crates/emberkv-sim/src/harness.rs:104) | Bản sửa xử lý đúng trường hợp hết việc ở lượt 1.000.000. Tuy vậy, giới hạn cố định vẫn làm `run_until_idle` panic với máy sẽ hết việc sau một số lượt hữu hạn. Hợp đồng yêu cầu chạy đến khi hết cả I/O lẫn `WakeAt`. | Dùng máy giả của báo cáo trước, phát `WakeAt` đầu ở 1 ns và hẹn thêm 1 ns mỗi `tick` đến mốc 1.000.001 ns. `run_until_idle` panic trước khi xử lý lượt cuối. Test `busy_after_the_bound_panics` hiện xác nhận chính hành vi này. |
| 2 | CHẶN | [runner.rs:424](crates/emberkv-sim/src/runner.rs:424) | Kiểm trước toàn bộ lô làm lỗi cửa sổ ghi ở cuối lô che mất lỗi của hành động đứng trước. Theo `sim.md` mục 2, `Runner` phải thực hiện hành động theo thứ tự phát ra và dừng ở lỗi gặp trước. | Cho `open` phát `Fatal` rồi một `Write` có cửa sổ vượt bộ đệm. Thử riêng với hai `Write` hợp lệ vào cùng khối `SEG_BASE`, rồi một `Write` có cửa sổ vượt bộ đệm. HEAD trả `IO` trong cả hai trường hợp, ở cả debug và release. Cùng phép thử ở release với `runner.rs` của `b9dd2d4` trả đúng `FATAL` và `INV-10`. |
| 3 | NÊN SỬA | [runner.rs:1204](crates/emberkv-sim/src/runner.rs:1204) | Test API công khai đếm được hai lượt chạy, còn test qua `check_with` kiểm được `INV-13` ở bước 7. Bộ test vẫn bỏ lọt trường hợp `check_seed` chạy hai lượt rồi bỏ qua việc so digest. | Thay thân `check_seed` bằng `run_seed(sc, seed)?; run_seed(sc, seed).map(drop)`. `cargo test -p emberkv-sim` vẫn qua. |
| 4 | NÊN SỬA | [runner.rs:432](crates/emberkv-sim/src/runner.rs:432) | Bộ test chưa kiểm digest theo thứ tự phát hành động trong cùng một lô. | Đảo thứ tự vòng gọi `Action::digest` bằng `out.iter().rev()`. Bộ test của crate vẫn qua. Phép thử bổ sung cho `open` phát `Write` rồi `Sync` và tự tính CRC32C theo thứ tự đó qua trên HEAD, trượt với đột biến. |
| 5 | NÊN SỬA | [runner.rs:206](crates/emberkv-sim/src/runner.rs:206) | Bộ test đồng hồ bắt được lỗi bỏ phần giây tròn nhưng chưa kiểm quãng nhảy lấy từ dòng RNG con thứ ba theo hợp đồng. | Đổi `fault_rng` thành bản sao của `lat_rng`. Bộ test của crate vẫn qua. Phép thử bổ sung dùng khoảng cách 750 ms giữa các request, bật nhảy sau mỗi bước và đối chiếu `wall_s` với dòng RNG thứ ba. Phép thử qua trên HEAD và trượt với đột biến. |

### Đã kiểm những gì

- Đọc `git show` của cả hai commit sau `b9dd2d4`, gồm bản sửa T-1.8 và bản sửa `SimDisk` của T-1.6. Các test `Trim`, `Sync` và đối chiếu mô hình tham chiếu của `SimDisk` đều qua. Soát R4 theo D-21 từ `97fa663` và `5119b64`, vì nhánh review chưa chứa hai commit này.
- Thử lại cả bốn phát hiện cũ. Máy hết việc đúng lượt 1.000.000 đã trả về. Một lệnh ghi có cửa sổ vượt bộ đệm trả `IO` ở cả debug và release. Ba đột biến bỏ giây tròn, bỏ gộp `WakeAt` và bỏ thực thi `Trim` đều bị test tương ứng bắt.
- Với `check_seed`, dùng chung `check_with` cho API và máy giả là phù hợp khi API dựng `ToyStore`. Test qua hàm dùng chung bắt đúng `INV-13` ở bước 7. Bộ đếm chỉ có dưới `cfg(test)`, theo từng luồng, và bắt được đột biến chỉ chạy một lượt.
- Đối chiếu cả tám mục nghiệm thu. Sinh lại bảng va chạm và so khớp đủ 48 key. `run_seed` qua seed 0–19, digest lặp lại đúng và seed 0 khác seed 1. Chạy thêm `check_seed` cho seed 0–199, tất cả đều qua ở debug và release. Kiểm các nhãn lỗi, metadata và giới hạn 50 sự kiện, thứ tự `Write` → `Sync` → `OK`, TTL, đóng kết nối, tắt êm và mất ghi chưa bền khi crash.
- Mọi thử nghiệm chạy trên bản sao trong `/tmp`. Worktree vẫn sạch.

### Chưa kiểm được

- Nhánh này chưa có `scripts/check.sh` và `scripts/sim.sh`. Bốn lệnh cổng được chạy riêng và dải 200 seed được chạy trực tiếp qua API.
- Bắt panic và xuất nhãn `PANIC` qua CLI thuộc T-1.10.