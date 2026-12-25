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
## Review lại lần 2

- **Commit:** `e4ff64632ac7133df9b903707d1bcc33381f9c7e` (`T-1.9: fix review round 1 (wipe past the log tail, observation one GET per step, own bound for opening) [INV-1, INV-2, INV-19, INV-22]`)
- **Cổng chạy lại:** `cargo fmt --all -- --check` qua. `cargo clippy --workspace --all-targets -- -D warnings` qua. `cargo test --workspace` qua: 290 test qua, 0 trượt, 1 `#[ignore]` (test sinh bảng key trùng tag). `scripts/lint-core.sh` in `LINT OK`.
- **Kết luận:** ĐẠT

### Phát hiện

| # | Mức (CHẶN, NÊN SỬA, GHI CHÚ) | File:dòng | Vấn đề | Cách tái hiện |
|---|---|---|---|---|
| 1 | NÊN SỬA | [scenario.rs:114](crates/emberkv-sim/src/scenario.rs:114) | Mỗi GET quan sát giờ tốn một bước, nhưng `steps` của `toy` vẫn là 3 000, nên mỗi seed kiểm ít hơn hẳn. Trung bình một seed còn 831 request của workload (trước 1 931), và còn 6,3 crash rơi vào lúc chạy workload (trước 14,8). 8,5 crash khác rơi vào lúc quan sát, khi `ToyStore` không có lần ghi nào đang chờ. Chú thích "About 15 crashes in a seed; a durable write is in flight at a good share of them" không còn đúng. Đây là lý do toy-AckBeforeSync giảm từ 189 xuống 156. Không vi phạm nghiệm thu, nhưng cổng `sim-full: 2000 toy` yếu đi. Nên tăng `steps` (cỡ 7 000) và sửa chú thích. | Trên bản sao của `be2e119` và `e4ff646`, in một dòng ở mỗi request của workload và ở đầu `Runner::crash` (kèm `mode`), rồi chạy `run_seed` của `toy` với seed 0 đến 199. |
| 2 | NÊN SỬA | [tests/toy.rs:839](crates/emberkv-sim/tests/toy.rs:839) | Không test nào bắt được việc bỏ crash trong lúc mở lại (bước 4 của Hợp đồng: "Crash cũng có thể rơi vào bước 4, 5 hoặc 6"). Test mới chỉ canh bước 5 và 6. Code hiện tại đúng, chỉ thiếu test. | Trên bản sao, đổi `may_crash` thành `!matches!(self.mode, Mode::Opening { .. }) && self.feeding && ...`. Toàn bộ test của `emberkv-sim` vẫn qua. |
| 3 | NÊN SỬA | [toy.rs:452](crates/emberkv-sim/src/toy.rs:452) | Lúc mở, kho phát thêm `Write`, `Sync`, `Trim` trước `Ready`. Spec T-1.9 mục "`ToyStore` đọc lại log" chỉ nói phát `Read`, rồi "đuôi log là offset của khối đó, và máy sang `Ready`". Hành vi mới là cần thiết để đạt nghiệm thu 2, nhưng spec chưa được cập nhật (R2). `OPEN_STEPS` và việc không tính bước mở lại, bước gửi GET vào ngân sách cuối lần chạy cũng chưa có ở `sim.md` mục 6.6. Cần người đồng ý thêm vài câu vào hai tài liệu. | Đối chiếu spec T-1.9 và `sim.md` mục 6.6 với `finish_boot`, `on_wipe_written`, `on_wipe_synced`, `Runner::run`. |
| 4 | GHI CHÚ | [runner.rs:476](crates/emberkv-sim/src/runner.rs:476) | Bước chờ Reply của GET quan sát vẫn tính vào ngân sách cuối lần chạy, nên INV-22 có thể được báo khi hàng còn `WakeAt` và máy vẫn đang trả lời. Bước 6 của Hợp đồng chỉ nêu "hàng rỗng", còn `sim.md` mục 6.6 cho phép cắt theo ngân sách, nên không tính là lỗi. `toy` không tới được đường này vì trả GET ngay. Cần nhớ khi thêm kịch bản đọc nguội có nhiều key. | `keys_per_class = 4`, không ép trùng tag, `crash = Chance::ALWAYS`, máy giả trả mỗi GET qua một `WakeAt` riêng. `steps = 2` và `4` báo INV-22, `steps = 8` trở lên trả `Ok`. |
| 5 | GHI CHÚ | [runner.rs:685](crates/emberkv-sim/src/runner.rs:685) | Không test nào canh việc đặt lại `open_steps` về 0 khi crash. Thiếu dòng này, số bước mở cộng dồn qua các lần crash và có thể báo sai INV-19 ở lần chạy rất dài. | Trên bản sao, xoá dòng `self.open_steps = 0;` trong `crash`. Mọi test vẫn qua. |
| 6 | GHI CHÚ | [workload.rs:414](crates/emberkv-sim/src/workload.rs:414) | `src/workload.rs` vẫn bị sửa ngoài "Chạm file". Thay đổi chỉ nằm trong unit test và khó tránh: `toy` giờ có TTL 20% nên assert cũ chắc chắn trượt. Người điều phối nên ghi nhận ngoại lệ này. | `git diff 9410845 HEAD -- crates/emberkv-sim/src/workload.rs` |

### Đã kiểm những gì

**Sáu phát hiện của lần 1**

- **#1 (log rách):** đã sửa. Test mới dựng đúng ca `DELETE keep` giấu trong value. Bỏ bước xoá, hoặc chỉ xoá một khối, thì test trượt.
- **#2 (Reply cho GET chưa gửi):** đã sửa. GET chỉ vào `waiting` khi được gửi. Đưa mọi GET vào `waiting` từ đầu thì `reply_to_an_unsent_observation_get_is_inv_22` trượt.
- **#3 (điểm crash):** đã sửa. Có crash ngay sau kiểm cấu trúc và giữa các GET. Cấm crash lúc quan sát thì test trượt.
- **#4 (ngân sách cắt ngang mở lại):** đã sửa. Tính bước mở vào ngân sách thì `reopen_at_the_end_of_the_run_is_not_cut_short` trượt.
- **#5 (cặp nhóm, key):** đã sửa. Lặp key đầu tiên thì `check_invariants_once_at_ready_after_each_reopen` trượt.
- **#6 (`workload.rs`):** assert gốc `ttl_s == 0` được giữ, chạy trên `toy` với `ttl_pct = 0`. Xem phát hiện 6.

**Các điểm được yêu cầu xem kỹ**

- **(a) Quan sát từng bước:** đúng `sim.md` mục 2, 6.2 và Hợp đồng. `check_now` chạy ngay khi `Ready`, trước GET đầu tiên. Workload không sinh request cho tới khi quan sát xong. Crash giữa chừng xoá hàng và làm lại từ đầu. Kiểm định kỳ có thể rơi vào giữa lúc `Ready` và GET đầu tiên; mục 6.4 yêu cầu lần kiểm đó. Mục 6.3 (tắt êm) chưa có đường chạy ở việc này.
- **(b) Chạy vô hạn hoặc báo sai:** đọc code không thấy đường chạy vô hạn. Vòng chính bị chặn bởi `steps`, mỗi lần mở bởi `OPEN_STEPS`, số bước gửi GET bởi số key, phần chờ còn lại bởi `steps`. Sau khi ngừng workload không còn crash nên chỉ còn tối đa một lần mở lại. Theo kích thước đĩa và lô đọc, `toy` mở log đầy trong chưa tới 100 bước, cách xa giới hạn. Đường báo INV-22 sớm duy nhất tìm thấy là phát hiện 4.
- **(c) Xoá sau đuôi log:** thử ngẫu nhiên 6 000 seed, mỗi seed 8 lần mở, đĩa 3 đến 16 khối, value giấu bản ghi PUT và DELETE hợp lệ ở mọi ranh giới khối. Crash rơi trước `ReadDone` (5 882 lần), khi `Write` xoá chưa hoàn tất (4 023) và khi `Sync` chưa hoàn tất (4 126). Không mất dữ liệu đã xác nhận, không có trạng thái lạ, không vi phạm INV-10, kể cả khi đuôi sát cuối đĩa. Cùng bài thử trượt khi bỏ bước xoá hoặc chỉ xoá một khối. Bỏ `Trim` thì nhiều test trượt.
- **(d) Hai test bị sửa:** giữ đúng ý cũ. `check_seed_returns_the_failure` vẫn cho một PUT không có trả lời (3 bước mở, 4 PUT, 7 bước chờ, INV-22 ở bước 14) và vẫn so toàn bộ `Failure` với `run_seed`; nuốt lỗi thì test trượt. `mix_follows_the_scenario` trượt khi workload bỏ qua `ttl_pct`.
- **(e) Biên phát hiện:** không vi phạm nghiệm thu 4. Seed trượt đầu tiên của cả năm lỗi đều là 0. Nguyên nhân giảm ở phát hiện 1.

| Kịch bản | Trượt trong 200 seed, `be2e119` | Trượt trong 200 seed, `e4ff646` | Trượt trong 3 000 seed, `e4ff646` | ID được báo |
|---|---|---|---|---|
| `toy` | 0 | 0 | 0 | không có |
| `toy-StaleRead` | 198 | 185 | 2 756 | chỉ INV-3 |
| `toy-WrongKey` | 200 | 200 | 3 000 | chỉ INV-2 |
| `toy-AckBeforeSync` | 189 | 156 | 2 328 | chỉ INV-1 |
| `toy-IgnoreTtl` | 200 | 200 | 3 000 | chỉ INV-5 |
| `toy-NonDeterministic` | 200 | 200 | 3 000 | chỉ INV-13 |

**Cập nhật tài liệu v6:** `toy-WrongKey` chỉ chọn value còn hạn và `toy-StaleRead` không dựng value cũ từ log. Đảo từng điều kiện thì có test trượt.

**Độ nhạy của test:** thử 19 biến thể trên bản sao ở `/tmp`. 17 biến thể bị bắt, 2 biến thể lọt là phát hiện 2 và 5.

**Phạm vi và R4:** diff chỉ chạm `emberkv-sim` và báo cáo review, không chạm `emberkv-core`. Worktree vẫn sạch sau khi review, các bản sao đã xoá.

### Chưa kiểm được

- `scripts/check.sh`, `scripts/sim.sh` và dòng lệnh `emberkv-sim` chưa có trên nhánh (T-1.10). Các dải seed ở trên chạy bằng test tạm gọi `check_seed`.
- Đường `Shutdown`, `Stopped` rồi mở lại qua `Runner` (`sim.md` mục 6.3) thuộc chặng 6.
- `Trim` không có tác dụng (`trim_noop`) chưa được `Runner` tiêm ở chặng này. Chỉ suy luận từ code: vùng đã là byte 0 bền trước `Trim` nên kết quả không đổi.
