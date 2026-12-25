# Review T-1.7

- **Commit:** `adf7ac5c6a2978b9f289996ccac7e709f62a8831`
- **Cổng chạy lại:** `cargo fmt --all -- --check`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo test --workspace` và `scripts/lint-core.sh` đều qua. Workspace có 96 test qua, gồm 47 test của `emberkv-sim`. Lint in `LINT OK`.
- **Kết luận:** CHẶN

## Phát hiện

| # | Mức (CHẶN, NÊN SỬA, GHI CHÚ) | File:dòng | Vấn đề | Cách tái hiện |
|---|---|---|---|---|
| 1 | CHẶN | [model.rs:398](crates/emberkv-sim/src/model.rs:398) | PUT nhận `NOT_FOUND` bị báo `INV-23` đúng, nhưng `forget` giữ PUT trong danh sách ở trạng thái không rõ. Theo mục 6.7, lệnh ghi nhận mã khác `OK` phải bị loại. | Gửi PUT bền, trả `NOT_FOUND`, rồi cho GET trả value của PUT đó. GET được chấp nhận, trong khi phải báo `INV-6`. |
| 2 | CHẶN | [model.rs:216](crates/emberkv-sim/src/model.rs:216) | `settle` chỉ xác nhận ứng viên đang không rõ. Một PUT đã được GET quan sát khi còn chờ `OK` có thể quay về trạng thái không rõ khi kết nối đóng. Mục 6.7 yêu cầu chốt ứng viên đã khớp qua quan sát. | Xác nhận PUT bền `v1`, gửi PUT `v2`, cho GET trên kết nối khác trả `v2` trước khi PUT có phản hồi. Đóng kết nối của PUT `v2`, rồi cho GET kế tiếp trả `v1`. Model chấp nhận `v1`, trong khi phải báo `INV-3`. |
| 3 | CHẶN | [model.rs:244](crates/emberkv-sim/src/model.rs:244), [model.rs:381](crates/emberkv-sim/src/model.rs:381) | Model kiểm pha khi gặp `ERR_NOT_READY` hoặc `ERR_SHUTTING_DOWN`, nhưng vẫn chấp nhận phản hồi bình thường hoặc `ERR_FULL` ở pha phải từ chối request mới. `architecture.md` mục 4.2 quy định phản hồi bắt buộc cho `Booting` và `Draining`. | Gửi PUT hợp lệ lúc `Booting`, trả `OK` hoặc `ERR_FULL`. Gửi PUT lúc `Draining`, trả `OK`. Cả ba được chấp nhận, trong khi phải báo `INV-23`. |
| 4 | CHẶN | [model.rs:569](crates/emberkv-sim/src/model.rs:569) | Khi quan sát cache ngay sau crash, kiểm chữ ký chạy trước quy tắc cache phải rỗng. Mục 6.2 và nghiệm thu 7 quy định `INV-4` nếu cache trả value trong lần quan sát này. | Gọi `on_crash`, rồi quan sát một key cache trả `Value([1])`. Model báo `INV-2`, trong khi phải báo `INV-4`. |
| 5 | CHẶN | [model.rs:619](crates/emberkv-sim/src/model.rs:619) | Khi quan sát cache sau tắt êm, Model dùng cả tập ứng viên của GET lúc chạy. Mục 6.3 và nghiệm thu 8 yêu cầu bản mới nhất hoặc `NOT_FOUND`. | Xác nhận PUT cache `v1`, gửi PUT `v2`, đóng kết nối trước khi có phản hồi, rồi gọi `on_clean_restart`. Quan sát `v1` được chấp nhận, trong khi theo mục 6.3 phải báo `INV-3`. |
| 6 | CHẶN | [model.rs:627](crates/emberkv-sim/src/model.rs:627) | Sau tắt êm, value bền đã hết hạn bị gắn `INV-5` theo bảng GET lúc chạy. Mục 6.3 và nghiệm thu 8 gắn `INV-1` cho kết quả bền khác mô hình. | Xác nhận PUT bền gửi lúc 1000 với TTL 10 giây, gọi `on_clean_restart`, rồi quan sát đúng value đó lúc 1010. Model báo `INV-5`, trong khi ứng viên cho `NOT_FOUND` và phải báo `INV-1`. |
| 7 | NÊN SỬA | [model.rs:864](crates/emberkv-sim/src/model.rs:864) | Test TTL ghi nhận `OK` của PUT lúc 1005 rồi mới gửi GET với `wall_s = 1000`. Đồng hồ mô phỏng phải đi tới. | Đổi thời điểm gửi GET đầu thành 1005, giữ các mốc trả lời 1009 và 1010. Chuỗi thời gian này đã qua trong test đối chứng ở `/tmp`. |

## Đã kiểm những gì

- Đọc `git log --oneline -5` và diff của commit. Đối chiếu từng mục Hợp đồng, quy ước chung về kiểu và vị trí unit test, cùng cả 20 tiêu chí nghiệm thu. Test hiện có cho nghiệm thu 7 và 8 bỏ sót các trường hợp ở phát hiện 4–6.
- Đối chiếu từng hàng và thứ tự ưu tiên của bảng GET, tập ứng viên khi chạy và khi mở lại, cách chốt lệnh không rõ, TTL tại lúc phát `Reply` và mã lỗi theo pha. Bốn test đối chứng với phản hồi hợp lệ đều qua. Tám test tái hiện xác nhận sáu phát hiện mức CHẶN.
- Kiểm ánh xạ `(conn, req_id)`, phản hồi lặp hoặc không có request đang chờ, `unanswered`, đóng kết nối khi crash và tắt êm, chu kỳ kiểm cấu trúc và bảng 24 ID.
- Thử tám đột biến độc lập trong `/tmp`. Suite bắt cả tám, gồm đổi chu kỳ 64 thành 63, đổi biên hết hạn, nới `ERR_NOT_READY`, bỏ so phần sau chữ ký, giữ PUT bị từ chối, bỏ xác nhận lệnh không rõ, bỏ kiểm cache trước crash và bỏ đóng kết nối khi tắt êm. Hai thay đổi thăm dò cho phát hiện 1 và 6 đều qua cả 47 test hiện có, xác nhận khoảng trống kiểm thử.
- Soát tay R4 theo D-21 tại commit `97fa663`. Diff T-1.7 chỉ chạm `emberkv-sim`. Qua soát các lời gọi và macro trong `emberkv-core`, không phát hiện đường I/O, đọc đồng hồ hay sinh số ngẫu nhiên. Worktree sạch sau review.

## Chưa kiểm được

- `scripts/check.sh` và `scripts/sim.sh` chưa có trên nhánh. Đã chạy riêng bốn lệnh thành phần của `check.sh`. Cổng mô phỏng `quick` và luồng crash, tắt êm qua `Runner` chưa chạy được trên commit này.
## Review lại lần 2

- **Commit:** `2c2a1795fc058c033e3e8e3324fee2c0bf537728` (`T-1.7: fix review drop non-OK writes, settle seen writes, phase replies, restart observation rules`)
- **Cổng chạy lại:** `cargo fmt --all -- --check` qua. `cargo clippy --workspace --all-targets -- -D warnings` qua. `cargo test --workspace` qua 102 test, gồm 53 test của `emberkv-sim`. `scripts/lint-core.sh` in `LINT OK`.
- **Kết luận:** CHẶN

### Phát hiện

| # | Mức (CHẶN, NÊN SỬA, GHI CHÚ) | File:dòng | Vấn đề | Cách tái hiện |
|---|---|---|---|---|
| 1 | CHẶN | [model.rs:432](crates/emberkv-sim/src/model.rs:432) | Ngoại lệ mới cho `bad = true` cho phép trả mã lỗi kiểm tra đầu vào khi request đã được đưa vào máy ở pha `Booting` hoặc `Draining`. `sim.md` mục 6.7 yêu cầu `bad = true` để các mã đó có thể hợp lệ. `architecture.md` mục 4.2 và 13.3 còn buộc máy trả mã từ chối của pha cho request mới. | Gửi GET có key rỗng với `bad = true` ở từng pha và trả `ERR_BAD_REQUEST`. Cả hai được chấp nhận, trong khi phải báo `INV-23`. Đối chứng với `ERR_NOT_READY` và `ERR_SHUTTING_DOWN` tương ứng đều qua. |
| 2 | CHẶN | [model.rs:444](crates/emberkv-sim/src/model.rs:444) | Ở `Ready`, `Model` chấp nhận `OK` cho PUT sai và xác nhận luôn lệnh ghi. `architecture.md` mục 9 và 18 yêu cầu kiểm giới hạn trước khi ghi và trả `ERR_TOO_LARGE` khi value vượt giới hạn. | Gửi PUT bền với value dài `VAL_MAX + 1`, có chữ ký hợp lệ và `bad = true`. Trả `OK`, rồi cho GET hợp lệ trên cùng key trả value đó. Cả hai đều qua. Phản hồi `OK` đầu tiên phải bị báo `INV-23`. |
| 3 | CHẶN | [model.rs:637](crates/emberkv-sim/src/model.rs:637) | Sau tắt êm, `NOT_FOUND` bỏ qua bước chốt ngay cả khi khớp với DELETE mới nhất. `sim.md` mục 6.7 chỉ miễn chốt `NOT_FOUND` của cache trong lúc chạy. Việc bỏ chốt cho phép bản cũ xuất hiện ở GET tiếp theo. | PUT cache `v1` nhận `OK`, gửi DELETE cùng key rồi đóng kết nối trước phản hồi. Gọi `on_clean_restart`, quan sát `NOT_FOUND`, sau đó cho GET thường trả `v1`. Model chấp nhận `v1`, trong khi DELETE đã khớp quan sát và GET phải báo `INV-3`. |
| 4 | NÊN SỬA | [model.rs:1669](crates/emberkv-sim/src/model.rs:1669) | Test quan sát value cache sau tắt êm dừng ngay khi bản mới nhất được chấp nhận. Nó bỏ sót hồi quy trong bước chốt bản vừa thấy. | Bỏ riêng lời gọi `settle` khi quan sát value cache sau tắt êm. Cả 53 unit test vẫn qua. Test bổ sung xác nhận PUT `v1`, để PUT `v2` không rõ, quan sát `v2` sau tắt êm rồi GET thấy `v1` bắt được đột biến này. |

### Đã kiểm những gì

- Đọc `git log --oneline 4478438..HEAD` và `git show` của commit duy nhất trong khoảng đó. Đối chiếu toàn bộ `Model` và `Checker` với Hợp đồng, quy ước chung và 20 tiêu chí nghiệm thu.
- Chạy lại các chuỗi tái hiện ở báo cáo trước qua `Checker`. Sáu ca CHẶN đều tái hiện trên `4478438` và cho đúng mã trên HEAD ở các chuỗi cũ. Ca NÊN SỬA về TTL đã dùng thời gian tiến từ 1000 qua 1005 đến 1009 và 1010. Phát hiện 1 ở trên nằm ở nhánh `bad = true` mới.
- Việc chốt PUT đã được GET quan sát trong khi còn chờ phản hồi phù hợp với `sim.md` mục 6.7. Qua `Checker`, PUT vẫn nằm trong `unanswered` cho tới khi kết nối đóng. `architecture.md` mục 6.3 và 9.3 quy định PUT bền được cài sau commit, rồi trả lời trước khi nhả khóa để GET cùng key chạy.
- Thử tám đột biến độc lập. Suite hiện có bắt bảy, gồm các hồi quy về mã lỗi, chốt lệnh ghi, khôi phục và biên TTL. Test bổ sung bắt đột biến còn lại ở phát hiện 4.
- Soát R4 theo D-21 tại `97fa663`. Diff T-1.7 không chạm `emberkv-core`. Mọi thử nghiệm chạy trên bản sao trong `/tmp`, và worktree sạch sau review.

### Chưa kiểm được

- HEAD chỉ có `scripts/lint-core.sh` trong `scripts/`. `scripts/check.sh`, `scripts/sim.sh` và `Runner` chưa có trên nhánh, nên chưa chạy được cổng mô phỏng `quick` hoặc luồng crash và tắt êm qua `Runner`.
## Review lại lần 3

- **Commit:** `00db4e691dbc23116ca4a5579d6713768aadc1d0` (`T-1.7: fix review phase error only outside Ready, defect codes for bad requests, settle cache NOT_FOUND after clean restart`)
- **Cổng chạy lại:** `cargo fmt --all -- --check` qua. `cargo clippy --workspace --all-targets -- -D warnings` qua. `cargo test --workspace` qua 106 test, gồm 57 test của `emberkv-sim`. `scripts/lint-core.sh` in `LINT OK`.
- **Kết luận:** CHẶN

### Phát hiện

| # | Mức (CHẶN, NÊN SỬA, GHI CHÚ) | File:dòng | Vấn đề | Cách tái hiện |
|---|---|---|---|---|
| 1 | CHẶN | [model.rs:381](crates/emberkv-sim/src/model.rs:381) | PUT buộc phải bị từ chối vẫn vào tập ứng viên. Việc loại lệnh chỉ diễn ra khi `on_reply` nhận phản hồi. Nếu kết nối đóng hoặc máy crash trước đó, lệnh chuyển sang không rõ và value của nó được chấp nhận. | Xác nhận PUT bền `v1`, gửi PUT `v2` dài `VAL_MAX + 1` với `bad = true` ở `Ready`. Khi PUT còn chờ, GET trả `v1` bị báo `INV-3` dù hợp lệ. Nếu đóng kết nối của PUT hoặc crash trước phản hồi, GET hoặc quan sát sau mở lại trả `v2` lại được chấp nhận thay vì `INV-6`. Ca PUT hợp lệ gửi ở `Draining` rồi crash cũng lọt. |
| 2 | CHẶN | [model.rs:699](crates/emberkv-sim/src/model.rs:699) | Sau tắt êm, `NOT_FOUND` khi PUT mới nhất còn hạn đi qua nhánh không chốt. GET thường sau đó lại xét chuỗi ứng viên cũ và có thể chấp nhận bản mà mục 6.3 đã loại ở thời điểm mở lại. | Xác nhận PUT cache `v1`, gửi PUT `v2` không TTL rồi đóng kết nối trước phản hồi. Gọi `on_clean_restart`, quan sát `NOT_FOUND`, rồi cho GET trả `v1` khi chưa có lệnh ghi mới. `Model` chấp nhận `v1` thay vì báo `INV-3`. |
| 3 | CHẶN | [model.rs:439](crates/emberkv-sim/src/model.rs:439) | Một PUT đã được GET quan sát có thể nhận `ERR_FULL` sau đó mà cả chuỗi vẫn qua. `on_reply` xóa lệnh ghi và bỏ qua mâu thuẫn với value đã trả. Mục 6.7 quy định lệnh ghi nhận mã khác `OK` không có hiệu lực. | Xác nhận PUT bền `v1`, gửi PUT `v2`, cho GET trả `v2` khi PUT còn chờ. Sau đó trả `ERR_FULL` cho PUT và cho GET kế tiếp trả `v1`. Cả ba phản hồi đều qua. Mâu thuẫn phải bị phát hiện khi nhận `ERR_FULL`. |
| 4 | NÊN SỬA | [model.rs:302](crates/emberkv-sim/src/model.rs:302), [model.rs:622](crates/emberkv-sim/src/model.rs:622) | Unit test bỏ sót mã hợp lệ của `STATS bad` và quy tắc `NOT_FOUND` của cache trong lúc chạy không chốt lệnh ghi. | Thử riêng hai đột biến. Đổi mã `STATS bad` thành `ERR_WRONG_SHARD`, hoặc bật chốt cache `NOT_FOUND` trong lúc chạy. Mỗi đột biến vẫn qua 57 unit test. Test bổ sung bắt cả hai, với ca cache dùng PUT `v1` đã xác nhận, DELETE không rõ, rồi GET lần lượt trả `NOT_FOUND` và `v1`. |

### Đã kiểm những gì

- Đọc `git log --oneline cd4ff27..HEAD` và `git show` của commit duy nhất. Đối chiếu `Model` và `Checker` với Hợp đồng, quy ước chung và cả 20 tiêu chí nghiệm thu.
- Chạy lại toàn bộ ca CHẶN và NÊN SỬA của hai báo cáo trước qua `Checker`. Các ca cũ đều cho kết quả mong đợi trên HEAD, kể cả chuỗi TTL `1000 → 1005 → 1009 → 1010` và hai ca chốt cache sau tắt êm. Unit test hiện tại bắt được đột biến bỏ chốt khi quan sát value cache.
- Quy tắc ưu tiên mã theo pha phù hợp với vòng đời shard. Ở `Ready`, mã theo khuyết tật đúng ở các biên đã thử. Với key rỗng đồng thời value quá giới hạn, cả `ERR_BAD_REQUEST` và `ERR_TOO_LARGE` đều có căn cứ và `ERR_WRONG_SHARD` bị bác. `STATS bad` nhận `ERR_BAD_REQUEST` vì `Op::Stats` không có key để phân loại theo độ dài hay shard.
- Soát tay R4 theo D-21 tại `97fa663`. Mọi thử nghiệm chạy trên bản sao trong `/tmp`. Worktree sạch sau review.

### Chưa kiểm được

- Nhánh chưa có `scripts/check.sh`, `scripts/sim.sh` và `Runner`. Đã chạy đủ bốn lệnh thành phần của `check.sh`. Cổng mô phỏng `quick` và luồng crash, tắt êm qua `Runner` chưa chạy được.
## Review lại lần 4

- **Commit:** `cd71fdfde8df4b738632200b0c560418565265d5` (`T-1.7: fix review refused writes never candidates, cache NOT_FOUND after clean restart means absent, seen write then error reply`)
- **Cổng chạy lại:** `cargo fmt --all -- --check` qua. `cargo clippy --workspace --all-targets -- -D warnings` qua. `cargo test --workspace` qua 111 test, gồm 62 test của `emberkv-sim`. `scripts/lint-core.sh` in `LINT OK`.
- **Kết luận:** CHẶN

### Phát hiện

| # | Mức (CHẶN, NÊN SỬA, GHI CHÚ) | File:dòng | Vấn đề | Cách tái hiện |
|---|---|---|---|---|
| 1 | CHẶN | [Nhánh `NOT_FOUND`](crates/emberkv-sim/src/model.rs:721), [kiểm phản hồi lỗi](crates/emberkv-sim/src/model.rs:504) | `NOT_FOUND` có thể chứng minh hiệu lực của một lệnh ghi bền còn chờ. Nhánh này chốt ứng viên nhưng bỏ qua dấu `seen`, nên `ERR_FULL` sau đó được chấp nhận dù lệnh bị từ chối là cách duy nhất giải thích kết quả GET. Theo `sim.md` mục 6.7, hiệu lực của lệnh nhận mã khác `OK` xuất hiện là `INV-6`. | **DELETE:** PUT bền `v1` không TTL nhận `OK`. Gửi DELETE cùng key, cho GET trả `NOT_FOUND` khi DELETE còn chờ, rồi trả `ERR_FULL` cho DELETE. **PUT hết hạn:** giữ `v1` như trên, gửi PUT `v2` với TTL 10 giây lúc 1000, cho GET trả `NOT_FOUND` lúc 1010 khi PUT còn chờ, rồi trả `ERR_FULL` cho PUT. Trong cả hai ca, `Checker` chấp nhận `ERR_FULL` và cả GET kế tiếp trả lại `v1`. Phải báo `INV-6` tại phản hồi `ERR_FULL`. |
| 2 | NÊN SỬA | [Test lệnh ghi phải bị từ chối](crates/emberkv-sim/src/model.rs:2019) | Unit test phủ PUT ngoài `Ready` và DELETE có `bad = true` ở `Ready`, nhưng bỏ sót DELETE ngoài `Ready`. Đột biến cho DELETE hợp lệ về đầu vào vào danh sách ghi ở mọi pha vẫn qua cả 62 unit test. | Trong bản sao, đổi điều kiện của riêng nhánh DELETE từ `takes_effect` thành `!bad`. Xác nhận PUT bền `v1`, gửi DELETE với `bad = false` ở `Draining`, rồi crash trước phản hồi. Bản gốc báo `INV-1` khi quan sát `NOT_FOUND` sau mở lại. Bản đột biến chấp nhận `NOT_FOUND`. |

### Đã kiểm những gì

- Đọc `git log --oneline 6a052cb..HEAD` và `git show` của commit duy nhất trong khoảng đó. Đối chiếu toàn bộ `Model` và `Checker` với Hợp đồng, quy ước chung và 20 tiêu chí nghiệm thu.
- Chạy lại qua `Checker` 16 test bao phủ mọi mục CHẶN và NÊN SỬA của ba báo cáo trước. Các chuỗi cũ đều cho kết quả mong đợi, kể cả biên TTL `1000 → 1005 → 1009 → 1010`. Test hiện có bắt được ba đột biến đã nêu trước đây về chốt value cache sau tắt êm, mã lỗi cho `STATS bad` và việc chốt `NOT_FOUND` cache trong lúc chạy.
- Việc loại sớm PUT và DELETE buộc phải bị từ chối phù hợp với quy tắc về pha và đầu vào. Giữ chữ ký của PUT cho phép bảng 6.1 nhận diện đúng value của lệnh vô hiệu và báo `INV-6`. Riêng quan sát nhóm bền sau tắt êm dùng `INV-1` theo mục 6.3.
- Dấu vắng đã chốt sau tắt êm phù hợp với `NOT_FOUND` của cache, kể cả khi PUT mới nhất còn hạn. Đã kiểm cả PUT được xác nhận lẫn PUT không rõ. Cả hai value cũ đều bị bác và PUT mới sau đó vẫn có thể được đọc.
- Báo `INV-6` khi PUT đã lộ đúng value rồi nhận `ERR_FULL` phù hợp với mục 6.7. Với `NOT_FOUND`, đã kiểm đối chứng cho DELETE bền trên key vốn rỗng và trường hợp cache có thể mất bản ghi trong lúc chạy. Cả hai vẫn cho phép `ERR_FULL` khi quan sát chưa chứng minh lệnh ghi có hiệu lực.
- Soát tay R4 theo D-21 tại `97fa663`. T-1.7 không chạm `emberkv-core`. Mọi thử nghiệm và đột biến chạy trong `/tmp`. Worktree sạch sau review.

### Chưa kiểm được

- HEAD chưa có `scripts/check.sh`, `scripts/sim.sh` và `Runner`. Đã chạy đủ bốn lệnh thành phần của `check.sh`. Cổng mô phỏng `quick`, luồng crash và tắt êm qua `Runner`, cùng kiểm tra đủ phản hồi tại `Stopped` và cuối lần chạy chưa kiểm được.
## Review lại lần 5

- **Commit:** `aa6ef9eda3282eb52bb0f64c2103ea8c6207fa71` (`T-1.7: fix review NOT_FOUND proving a pending write marks it seen, DELETE outside Ready test`)
- **Cổng chạy lại:** `cargo fmt --all -- --check` qua. `cargo clippy --workspace --all-targets -- -D warnings` qua. `cargo test --workspace` qua 114 test, gồm 65 test của `emberkv-sim`. `scripts/lint-core.sh` in `LINT OK`.
- **Kết luận:** ĐẠT

### Phát hiện

| # | Mức (CHẶN, NÊN SỬA, GHI CHÚ) | File:dòng | Vấn đề | Cách tái hiện |
|---|---|---|---|---|
| 1 | NÊN SỬA | [model.rs:312](crates/emberkv-sim/src/model.rs:312), [model.rs:315](crates/emberkv-sim/src/model.rs:315) | Unit test bỏ sót hai nhánh của `mark_if_proven`. (a) Commit nói dấu `seen` vẫn tới được một lệnh ghi còn chờ mà GET trước đã chốt, nhưng không test nào giữ hành vi đó. (b) Tập ứng viên khi bỏ `m` ra phải tính cả chuỗi lệnh không rõ nằm dưới `m`, nhưng cũng không test nào giữ điều này. | Thử riêng từng đột biến trong `/tmp`. **(a)** Đổi `if proven {` thành `if proven && list[m].state == WriteState::Sent {`. Cả 65 unit test vẫn qua. Test bắt được đột biến: PUT bền `v1` nhận `OK`, gửi DELETE `d1` rồi DELETE `d2`, GET trả `NOT_FOUND`, `d1` nhận `ERR_FULL`, GET trả `NOT_FOUND` lần nữa, rồi `d2` nhận `ERR_FULL`. Bản gốc báo `INV-6`. Bản đột biến chấp nhận, dù lúc này chỉ `d2` giải thích được GET thứ hai. **(b)** Đổi `candidates(&rest, rule.before, rule.scope)` thành `candidates(&rest, rule.before, Scope::Latest)`. Cả 65 test vẫn qua. Test bắt được đột biến: PUT bền `v0` nhận `OK`, DELETE nhận `OK`, PUT `v1` mất kết nối, DELETE `d` còn chờ, PUT `v3` mất kết nối, GET trả `NOT_FOUND`, rồi `d` nhận `ERR_FULL`. Bản gốc chấp nhận, vì DELETE đã xác nhận cũng giải thích được `NOT_FOUND`. Bản đột biến báo `INV-6`. |
| 2 | GHI CHÚ | [model.rs:312](crates/emberkv-sim/src/model.rs:312) | Đây là chiều ngược của giới hạn đã được chấp nhận cho hai lệnh cùng chờ. Khi bỏ `m` ra, phép tính coi các lệnh còn ở trạng thái "đã gửi" là có hiệu lực. Vì vậy `m` có thể bị đánh dấu dù mọi lệnh còn chờ cùng bị từ chối cũng giải thích được quan sát. Máy đúng không tạo ra được thứ tự này, vì lệnh ghi bền giữ khóa key tới khi có trả lời (`architecture.md` 6.3), nên trả lời của DELETE luôn tới trước GET. Ca này có hai lệnh chờ nên không tính CHẶN. | Trên key chưa từng ghi, gửi PUT `p1` rồi DELETE `d2`, cả hai còn chờ. GET trả `NOT_FOUND`, sau đó `d2` nhận `ERR_FULL`. Model báo `INV-6`, trong khi chuỗi "`p1` và `d2` cùng nhận `ERR_FULL`, key rỗng" vẫn nhất quán. |

### Đã kiểm những gì

- Đọc `git log --oneline c01f9db..HEAD`. Khoảng này có đúng một commit, `aa6ef9e`. Đã đọc `git show` của nó. Diff chỉ chạm `crates/emberkv-sim/src/model.rs` (131 dòng thêm, 15 dòng xóa), nằm trong "Chạm file".
- Đọc `AGENTS.md`, spec T-1.7 cùng quy ước chung, `sim.md` mục 5 và 6 (6.1–6.7), và bốn báo cáo review trước.
- **Lần 4, phát hiện 1 (CHẶN):** đã sửa. Tái hiện đúng hai chuỗi trong báo cáo qua `Checker` (kết nối riêng cho PUT, DELETE và GET), lần lượt cho DELETE và cho PUT hết hạn lúc 1010. Cả hai giờ báo `INV-6` tại phản hồi `ERR_FULL`. Đã thử thêm các ca chỉ một lệnh chờ giải thích được quan sát, và đều báo `INV-6` đúng:
  - PUT hết hạn đứng ngay trước một chuỗi lệnh không rõ;
  - DELETE đứng dưới chuỗi lệnh không rõ;
  - PUT cache bị GET thấy value rồi nhận `ERR_FULL`.
- **Đối chứng không đánh dấu sai:** các ca sau đều được chấp nhận:
  - DELETE bền trên key rỗng;
  - DELETE trên một DELETE đã xác nhận;
  - PUT hết hạn trên một PUT đã hết hạn;
  - cache mất bản ghi trong lúc chạy;
  - DELETE tới sau GET, khi GET trả `NOT_FOUND` thì báo `INV-3` và không đánh dấu;
  - lệnh đã bị đánh dấu rồi nhận `OK`.
- **Lệnh đã bị đánh dấu rồi mất trả lời:** nếu kết nối đóng, GET `v1` sau đó báo `INV-3`. Nếu crash, quan sát `v1` báo `INV-1`.
- **Lần 4, phát hiện 2 (NÊN SỬA):** đã sửa. Test `round4_2_delete_outside_ready_never_takes_effect` phủ `Booting`, `Draining` và `Stopped`. Đột biến DELETE từ `takes_effect` thành `!bad` giờ bị test này bắt.
- **Giới hạn người điều phối đã chấp nhận:** hai DELETE cùng chờ, GET trả `NOT_FOUND`, cả hai nhận `ERR_FULL`, rồi GET trả `v1`. Model chấp nhận cả chuỗi, đúng như đã ghi. Không tính đây là phát hiện.
- **Các ca CHẶN và NÊN SỬA của bốn lần trước:** 13 test `review1_*` và `round*` vẫn qua trên HEAD, gồm chuỗi TTL `1000 → 1005 → 1009 → 1010`.
- **Đối chiếu logic mới:** nhánh value đánh dấu mọi lệnh khớp, kể cả lệnh đã xác nhận. Việc này vô hại, vì phản hồi lặp bị chặn bằng `INV-22` trước khi xét dấu `seen`. Lệnh bị từ chối theo pha hoặc vì `bad` không bao giờ vào danh sách, nên không đụng tới dấu. Sau crash hoặc tắt êm, mọi lệnh "đã gửi" thành không rõ và thôi được chờ, nên dấu không còn được đọc.
- **Độ nhạy của test:** thử 10 đột biến trên `mark_if_proven`, lời gọi của nó và nhánh DELETE. Suite hiện có bắt 8. Hai đột biến còn lại nêu ở phát hiện 1, và 12 test bổ sung trong `/tmp` bắt được cả hai.
- **R4 theo D-21:** diff không chạm `emberkv-core`, `scripts/lint-core.sh` in `LINT OK`.
- Mọi thử nghiệm chạy trong worktree tạm `/tmp/r5/wt`, đã gỡ sau đó. Worktree `T-1.7` sạch, HEAD vẫn ở `aa6ef9e`.

### Chưa kiểm được

- HEAD chỉ có `scripts/lint-core.sh` trong `scripts/`. Chưa có `scripts/check.sh`, `scripts/sim.sh` và `Runner`. Đã chạy đủ bốn lệnh thành phần của `check.sh`. Chưa chạy được cổng mô phỏng `quick`, luồng crash và tắt êm qua `Runner`, cũng như kiểm đủ trả lời tại `Stopped` và cuối lần chạy.
- Chưa đo chi phí của việc chép cả danh sách lệnh ghi của key trong `mark_if_proven` ở mỗi GET `NOT_FOUND` khớp một lệnh ghi, khi chạy mô phỏng dài.
