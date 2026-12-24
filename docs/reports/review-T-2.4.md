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
## Review lại lần 2

- **Commit:** `41aed2e` (`T-2.4: fix review ERR_FULL PUT keeps the open segment; test Shutdown in handle alone and routing by configured seed`)
- **Cổng chạy lại:** `cargo fmt --all -- --check` qua (thoát 0). `cargo clippy --workspace --all-targets -- -D warnings` qua (thoát 0, không cảnh báo). `cargo test --workspace` qua: `emberkv-core` 161 test đạt (159 cũ cộng 2 test mới), `emberkv-hash` 14, `emberkv-buf` 6, các crate khác 0 test, không test nào trượt. `scripts/lint-core.sh` in `LINT OK`.
- **Kết luận:** ĐẠT

### Phát hiện

| # | Mức (CHẶN, NÊN SỬA, GHI CHÚ) | File:dòng | Vấn đề | Cách tái hiện |
|---|---|---|---|---|
| 1 | NÊN SỬA | [shard.rs:218](crates/emberkv-core/src/shard.rs:218) | Phát hiện #4 của review trước chưa được sửa, mới chỉ có thêm comment. Các test chạy lõi qua nhiều sự kiện vẫn dùng `Rig` trong `emberkv-core`, trái quy ước chung của chặng 2 (`docs/stages/stage-2.md` dòng 21). Sai lệch này không thuộc hai loại được phép báo sau ở PROCESS mục 6, nhưng không được ghi vào `docs/STATE.md` mục "Câu hỏi mở" (R8). Comment còn nói các test đó sẽ được chuyển sang `Harness` ở T-2.6, mà không đúng: nghiệm thu 5 của T-2.6 chỉ dựng lại kịch bản 1 đến 6 của T-2.5, không có việc nào chuyển test của T-2.4. Lý do gốc là có thật: `Harness` nằm ở `task/T-1.8` (`crates/emberkv-sim/src/harness.rs:31`), và nhánh này chưa có nó. | `git merge-base --is-ancestor task/T-1.8 HEAD` trả "không" (nhánh chưa có T-1.8). `grep -rn Harness crates/` chỉ ra comment ở shard.rs:218–219. Đối chiếu với nghiệm thu 5 của T-2.6 (`docs/stages/stage-2.md` dòng 266). |
| 2 | GHI CHÚ | [ops.rs:185](crates/emberkv-core/src/ops.rs:185) | PUT truyền `Time` đã kẹp (`wall_s = wall`) vào `append_new`, nên `created_s` của segment mới là thời gian của kho chứ không phải `now.wall_s` thô. Spec chỉ ghi `created_s = now.wall_s` ở mức `SegTab::alloc_ram` (T-2.3), không quy định PUT phải truyền giá trị nào, nên không tính là lỗi. Chỉ ghi lại để biết là chưa có test nào khoá hành vi này. | Đột biến: thay `wall_s: wall` bằng `wall_s: now.wall_s` ở ops.rs:187. Cả 161 test lõi vẫn qua. |

### Đã kiểm những gì

- Đọc AGENTS.md (R4), PROCESS.md mục 6 và 7, spec T-2.4 cùng quy ước chung của chặng 2, architecture.md mục 4.1, 4.2, 6.2, 6.3, 8.2, 8.5, 9, 9.1, 9.2, 9.4, 18, 19, và D-21 (tại commit `5119b64`). Đọc báo cáo review trước ở `docs/reports/review-T-2.4.md`. Chạy `git log --oneline 4918e0d..HEAD`: chỉ có một commit sửa là `41aed2e`. Đọc toàn bộ diff của nó cùng toàn bộ `ops.rs` và `shard.rs` hiện tại.
- Commit sửa đúng tiền tố `T-2.4: fix review …` (R7). Commit chỉ chạm `ops.rs` và `shard.rs`, đều nằm trong "Chạm file". Có test tái hiện cho từng lỗi đã sửa (R6). Bản sửa không thêm đường dẫn std, macro, `unwrap`, `expect` hay `panic!` nào ngoài code test. Soát R4 bằng mắt theo D-21: không có I/O, không đọc đồng hồ, không sinh số ngẫu nhiên.
- **Phát hiện #1 (CHẶN) đã sửa đúng.** Giờ `append_new` cấp segment mới trước, rồi mới đóng segment cũ và đưa nó vào hàng vùng mới. `alloc_ram` thất bại ở nhánh `ram_free() == 0` trước khi đổi bất kỳ trạng thái nào. `SegTab::append` thất bại cũng không đổi gì. Vậy một PUT nhận `ERR_FULL` không để lại dấu vết. Test mới `err_full_put_does_not_change_the_next_put` làm đúng cách tái hiện của review trước: hai shard 8 segment, PUT 1.016 lần, segment mở còn đúng 3.048 byte, PUT lớn trên shard thứ nhất nhận `ERR_FULL`, rồi PUT `s=v` trên cả hai shard đều trả `OK`, vào cùng segment mở, và `snapshot` của hai shard bằng nhau. Kiểm độ nhạy bằng đột biến trong bản sao ở `/tmp`. Đặt lại thứ tự cũ (đóng segment và xoá `open_new` trước khi cấp) bị bắt. Chỉ `seal` trước khi cấp cũng bị bắt. Cấp trước nhưng quên `seal` và `push_back` bị `full_segment_is_sealed_and_queued_in_the_new_area` bắt. Test cũ `put_without_a_free_segment_is_err_full_and_changes_nothing` bỏ assertion sai (PUT nhỏ phải nhận `ERR_FULL`) và kiểm thêm bằng `snapshot`. Thay đổi này không làm test yếu đi. Với bộ giới hạn hiện tại, một bản ghi tối đa 8.232 byte luôn vừa segment mới, nên nhánh cấp xong rồi mới thất bại không xảy ra được.
- **Phát hiện #2 (CHẶN) đã sửa đúng.** Test nghiệm thu 10 giờ gọi riêng `Machine::handle(Shutdown)`, rồi kiểm ngay có đúng một `Action::Stopped` và `phase()` là `Stopped`, trước khi gọi `tick`. Sau đó test kiểm `tick` không phát gì. Chạy lại đúng đột biến của review trước (`handle` chỉ sang `Draining`, còn `tick` chuyển sang `Stopped` và phát action): test bị bắt. Biến thể `handle` phát `Stopped` nhưng chỉ chuyển pha trong `tick` cũng bị bắt.
- **Phát hiện #3 (NÊN SỬA) đã sửa đúng.** Test mới `routing_uses_the_configured_hash_seed` dùng seed 7. Nó tìm một key thuộc shard 0 với seed 7 nhưng thuộc shard 1 với `0x5EED`, và một key ngược lại. Test kiểm PUT, GET và `ERR_WRONG_SHARD`, rồi kiểm ô nằm ở probe tính bằng seed 7. Đột biến `self.cfg.hash_seed` → `0x5EED` ở `check_request` bị bắt. Chỉ phép định tuyến dùng seed cố định còn chỉ mục dùng seed cấu hình cũng bị bắt.
- **Phát hiện #4 (NÊN SỬA):** chưa sửa, xem phát hiện 1 ở trên.
- Độ nhạy của toàn bộ test T-2.4, 21 đột biến tự viết: 19 bị bắt, 2 sống. Các đột biến bị bắt: GET hết hạn không gỡ ô; ranh hết hạn `<` thay cho `<=`; không kẹp thời gian của kho; `expire_at` tính từ `now.wall_s` thô; ghi đè giữ `freq` cũ; bỏ bộ lọc "vừa bị bỏ"; không giảm `rec_live` khi ghi đè; DELETE để lại ô cache nguội; kiểm nhóm sau kiểm shard; so key bỏ bit nhóm; so key bỏ byte key; `ConnClosed` hay sự kiện I/O đẩy đồng hồ của kho; PUT `ERR_FULL` vẫn tăng `put_cache`; cùng các đột biến ở ba mục trên. Hai đột biến sống: `created_s` lấy đồng hồ thô (phát hiện 2), và phục vụ request ở pha `Draining`. Đột biến thứ hai tương đương vì ở chặng 2 shard không bao giờ ở `Draining`.
- Soát lại Hợp đồng và 14 tiêu chí Nghiệm thu trên code hiện tại. Thứ tự kiểm là độ dài → nhóm → shard. Thời gian kho là `max(now.wall_s, wall_floor)`. `expire_at` dùng phép cộng bão hoà. Hàm so key so cả byte key lẫn bit nhóm. `freq` sau khi ghi đè theo mục 8.2. Không còn segment rỗi thì PUT nhận `ERR_FULL`. Có bảng khoá và `OpId`. `Stats` đủ 13 trường theo thứ tự bảng. `Shutdown` phát `Stopped` ngay trong `handle`, sau đó bỏ qua mọi sự kiện. `ConnClosed`, `ReadDone`, `WriteDone`, `SyncDone` không làm gì. `open` dưới `RAM_SEGS_MIN` phát `Fatal`. Bản sửa không làm hỏng đường nào khác: cả 161 test lõi qua.
- Mọi thử nghiệm làm trong một bản sao ở `/tmp` đã gỡ file `.git`, và bản sao đã xoá sau khi xong. Worktree `/home/a/code/wt/T-2.4` vẫn sạch (`git status --short` rỗng) và đầu nhánh vẫn ở `41aed2e`.

### Chưa kiểm được

- `scripts/check.sh` và `scripts/sim.sh quick`: nhánh không có hai script này, `scripts/` chỉ có `lint-core.sh`.
- Chưa chạy được kiểm tra qua mô phỏng (`Harness`, kịch bản `cache-ram`), vì nhánh chưa có T-1.8 và T-2.6.

### Quyết định của người điều phối về phát hiện 1 (lần 2)

`Rig` được giữ tạm vì `Harness` (T-1.8) chưa có trên nhánh. Khi mở `stage/2` (đã có T-1.8 qua `stage/1`), người điều phối thêm vào phạm vi T-2.6 việc chuyển các test nhiều sự kiện của T-2.4 sang `Harness` trong `crates/emberkv-sim/tests/`, và ghi câu hỏi mở này vào `docs/STATE.md` khi commit `stage-2: open`. Comment ở `shard.rs` sẽ được sửa cùng lúc.
