# Review T-1.9

- **Commit:** `0c9151a172921582d985c3fe60e4ae6742464de5`
- **Cổng chạy lại:** `cargo fmt --all -- --check`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo test --workspace` và `scripts/lint-core.sh` đều qua. Cargo ghi nhận 268 test qua và 1 test `#[ignore]` dùng để sinh bảng key trùng tag.
- **Kết luận:** CHẶN

## Phát hiện

| # | Mức (CHẶN, NÊN SỬA, GHI CHÚ) | File:dòng | Vấn đề | Cách tái hiện |
|---|---|---|---|---|
| 1 | CHẶN | [toy.rs:405](crates/emberkv-sim/src/toy.rs:405) | Lần mở lại thứ hai có thể đọc phần còn sót của một bản ghi rách thành một bản ghi riêng và làm mất dữ liệu đã xác nhận. CRC hợp lệ vẫn có thể xuất hiện trong phần value còn sót. Vi phạm INV-1 và nghiệm thu 2. | Ghi bền `keep`. Ghi tiếp một PUT hai khối có value chứa byte của một bản ghi DELETE `keep` tại ranh giới khối. Crash rách phần đầu với seed `3`. Lần mở lại đầu vẫn đọc được `keep`. Ghi bền một PUT một khối vào đuôi vừa khôi phục, crash rồi mở lại. GET `keep` trả `NotFound`. |
| 2 | CHẶN | [runner.rs:458](crates/emberkv-sim/src/runner.rs:458) | Runner đưa mọi GET quan sát vào `waiting` trước khi gửi. Reply cho một GET chưa tới máy được chấm như hợp lệ, bỏ lọt INV-22. | Dùng một key mỗi nhóm. Khi nhận GET quan sát `0`, máy giả trả `NotFound` cho cả `0` và `1`, rồi im lặng khi thật sự nhận GET `1`. `Runner::run` trả `Ok`. |
| 3 | CHẶN | [runner.rs:421](crates/emberkv-sim/src/runner.rs:421) | Chuyển sang `Ready`, kiểm cấu trúc và gửi toàn bộ GET quan sát diễn ra trước lần xét crash tiếp theo. Runner có thể crash khi còn chờ I/O hoặc Reply đến muộn, nhưng thiếu điểm crash ngay sau kiểm cấu trúc và giữa các GET trả ngay như Hợp đồng yêu cầu. | Đặt `crash = Chance::ALWAYS`, dùng máy giả mở lại qua một `WakeAt` và trả GET ngay. Nhật ký mỗi lần mở lại luôn là `Ready` → kiểm cấu trúc → cả hai GET → kiểm trước crash → mở máy mới. |
| 4 | CHẶN | [runner.rs:340](crates/emberkv-sim/src/runner.rs:340) | Ngân sách chờ Reply cuối lần chạy cũng cắt ngang quá trình mở lại. Runner báo INV-19 dù hàng vẫn còn `WakeAt` và lần mở lại đang tiến triển bình thường. | Đặt `steps = 2`, `crash = Chance::ALWAYS`. Máy đầu sẵn sàng ngay, các máy mở lại cần ba `WakeAt` để sang `Ready`. Runner báo INV-19 ở bước 4 khi lần mở lại cuối còn đúng một `WakeAt`. |
| 5 | NÊN SỬA | [tests/toy.rs:633](crates/emberkv-sim/tests/toy.rs:633) | Test đếm số GET trên kết nối riêng nhưng chưa kiểm cặp `(nhóm, key)`. | Trên bản sao, thay danh sách GET của mỗi nhóm bằng cùng số lần đọc key đầu tiên. `check_invariants_once_at_ready_after_each_reopen` vẫn qua. |
| 6 | NÊN SỬA | [workload.rs:414](crates/emberkv-sim/src/workload.rs:414) | Assert TTL mới phù hợp với `toy`, nhưng `src/workload.rs` nằm ngoài phạm vi T-1.9. Tỷ lệ cấu hình 20% đã có assert trong `scenario.rs`. | Đối chiếu `git show HEAD` với mục “Chạm file” của T-1.9 và danh sách “Luôn thuộc phạm vi”. |

## Đã kiểm những gì

- Đọc `git log --oneline -5` và `git show HEAD`, chỉ đánh giá commit cuối. Soát R4 bằng mắt theo D-21 từ `5119b64`, kể cả đường gọi qua kiểu suy luận và macro. Diff chỉ chạm `emberkv-sim`. Worktree vẫn sạch.
- Đối chiếu sáu tiêu chí nghiệm thu. Các ca gốc về PUT đã `SyncDone`, PUT chưa bền, ghi rách phần đầu, rách lỗ chỗ và `check_seed` của `toy` với seed `0..49` đều qua. Kiểm thêm đọc qua ranh giới lô, CRC sai, bản ghi vượt cuối đĩa và thử lại `ReadDone` lỗi. Ca ghi rách ở phát hiện 1 mở rộng tình huống nghiệm thu 2.
- Ép đủ bốn số phận ghi chưa bền qua `Runner` và đối chiếu từng mảnh 512 byte qua nhiều lần mở lại. Xác nhận `Fatal`, hàng rỗng khi còn `Booting` và `Stopped` khi mở lại đều báo INV-19. Máy thiếu Reply quan sát khi hàng rỗng báo INV-22. Máy giả ghi đúng một lần gọi `check_invariants` trước GET đầu tiên khi sang `Ready`. Crash trong lúc đợi Reply quan sát đến muộn bỏ được hàng cũ và mở lại tiếp.
- Đối chiếu đường chấm sau crash với `sim.md` §6.2 và đường chấm sau tắt êm với §6.3. Kiểm INV-13 bằng cách đổi riêng một hành động phát từ `open` lúc mở lại, từ `tick` lúc khởi động và từ GET quan sát. Cả ba lần đều báo khác biệt ngay tại hành động đó.
- Quét seed `0..199` cho cả năm lỗi cấy. Trong lượt quét, seed trượt đầu tiên lần lượt là `0` → INV-3, `0` → INV-2, `1` → INV-1, `0` → INV-5 và `0` → INV-13. Mọi lỗi thấy trong dải đều mang đúng ID dự kiến. Chạy lại các seed trượt của bốn lỗi tất định cho cùng `Failure`, gồm bước, thông báo và trace.
- Thử bảy biến thể trên bản sao. Test bắt được việc bỏ kiểm cấu trúc khi `Ready`, đổi nhãn `Fatal` lúc mở lại, bỏ CRC, tắt TTL mặc định và nuốt `Failure`. Cả 21 test tích hợp vẫn qua khi chỉ cho crash trong `Running`. Biến thể lặp key cũng lọt qua như phát hiện 5. Bản sửa `check_seed_returns_the_failure` giữ đúng ý test T-1.8. Test bắt được việc nuốt lỗi và vẫn đối chiếu toàn bộ `Failure` với `run_seed`.

## Chưa kiểm được

- `scripts/check.sh` và `scripts/sim.sh quick` chưa có trên nhánh.
- Đường chạy đầu cuối `Shutdown` → `Stopped` → mở lại theo `sim.md` §6.3 thuộc chặng 6. Lượt này kiểm quy tắc chấm qua các test `Model` hiện có.