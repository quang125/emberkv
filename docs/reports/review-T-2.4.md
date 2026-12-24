# Review T-2.4

- **Commit:** `9598e73d225c91c5b1b454886aef58af02153a10`
- **Cổng chạy lại:** `cargo fmt --all -- --check`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo test --workspace` và `scripts/lint-core.sh` đều qua. `emberkv-core` có 159 test đạt. Lint in `LINT OK`.
- **Kết luận:** CHẶN

## Phát hiện

| # | Mức (CHẶN, NÊN SỬA, GHI CHÚ) | File:dòng | Vấn đề | Cách tái hiện |
|---|---|---|---|---|
| 1 | CHẶN | [ops.rs:351](crates/emberkv-core/src/ops.rs:351) | PUT đóng segment đang mở và xoá `open_new` trước khi cấp segment thay thế. Nếu cấp thất bại, `ERR_FULL` làm mất phần dung lượng còn ghi được và đổi kết quả của PUT tiếp theo. Test hiện tại chỉ chụp trạng thái sau lần `ERR_FULL` đầu tiên và còn yêu cầu PUT nhỏ tiếp theo trả `ERR_FULL`. | Mở hai shard với 8 segment. Trên mỗi shard, PUT cùng key `k` 1.016 lần với value 8.192 byte. Segment cuối còn 3.048 byte. Gửi thêm một PUT lớn trên shard thứ nhất và nhận `ERR_FULL`. Sau đó PUT `s=v` trên cả hai shard. Shard thứ nhất trả `ERR_FULL`, shard đối chứng trả `OK`. |
| 2 | CHẶN | [shard.rs:391](crates/emberkv-core/src/shard.rs:391) | Test nghiệm thu 10 gọi `Rig::step`, chạy cả `handle` và `tick` trước khi kiểm action và phase. Vì vậy test chưa chứng minh chính lần `handle(Shutdown)` phát `Stopped` và hoàn tất chuyển pha. | Đổi `handle(Shutdown)` để chỉ chuyển sang `Draining`, rồi chuyển sang `Stopped` và phát action trong `tick`. Cả 159 test lõi vẫn qua. Test độc lập chỉ gọi `handle` qua trên commit gốc và trượt với đột biến. |
| 3 | NÊN SỬA | [ops.rs:676](crates/emberkv-core/src/ops.rs:676) | Các test định tuyến dùng cùng một seed, nên chưa phát hiện được việc bỏ qua `cfg.hash_seed`. Code hiện tại dùng đúng seed cấu hình. | Thay `self.cfg.hash_seed` bằng `0x5EED` khi xử lý request. Cả 159 test lõi vẫn qua. Test độc lập dùng seed `7` và một key thuộc shard 0 với seed `7`, thuộc shard 1 với seed `0x5EED`, bắt được lỗi. |
| 4 | NÊN SỬA | [shard.rs:183](crates/emberkv-core/src/shard.rs:183) | Các test chạy lõi qua nhiều sự kiện dùng `Rig` trong `emberkv-core`. Quy ước chung của chặng 2 yêu cầu dùng `Harness` và đặt các test này ở `crates/emberkv-sim/tests/`. | Đối chiếu `Rig::step` và các test gọi nó với `docs/stages/stage-2.md` dòng 21. Bản commit đang review chưa có `Harness`. |

## Đã kiểm những gì

- Đọc `git log --oneline -5`, kiểm diff commit và đối chiếu từng mục Hợp đồng cùng 14 tiêu chí Nghiệm thu. Mọi thử nghiệm chạy trên bản sao trong `/tmp`. Worktree sạch sau review.
- Kiểm PUT, GET, DELETE, ghi đè, giảm `rec_live`, TTL tại đúng ranh hết hạn, cộng bão hoà và PUT sau khi đồng hồ lùi. Thử thêm ba key trùng bucket và tag trong bucket tràn. Ghi đè, hết hạn và DELETE vẫn giữ đúng value của key còn lại. Bỏ phép so byte key hoặc bit nhóm đều làm test trượt.
- Kiểm một `Reply` đúng `conn` và `req_id` cho mỗi request trước `Stopped`, kể cả đường trả lỗi. Kiểm thứ tự độ dài → nhóm → shard, mã lỗi theo pha bằng trạng thái dựng tay, `Fatal` dưới ngưỡng RAM, và các sự kiện `ConnClosed`, `ReadDone`, `WriteDone`, `SyncDone`.
- Đối chiếu đủ 13 dòng `STATS` và thứ tự bảng, các bộ đếm sau PUT và GET, cách tính vị trí và giá trị của bộ lọc “vừa bị bỏ”, cùng `freq` khi GET và ghi đè. Bộ test hiện có bắt được 9 trong 11 đột biến thử độc lập.
- Soát R4 bằng mắt theo D-21 từ commit `5119b64`. `Time` đến từ tham số, phép băm dùng seed cấu hình và `writeln!` ghi vào `String` qua `fmt::Write`. Các đường gọi và macro của T-2.4 tuân thủ R4.

## Chưa kiểm được

- `scripts/check.sh` và `scripts/sim.sh quick` vì nhánh thiếu cả hai script. Nhánh cũng chưa có `Harness` hoặc kịch bản `cache-ram` để chạy kiểm tra qua mô phỏng.