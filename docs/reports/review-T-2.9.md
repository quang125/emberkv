# Review T-2.9

- **Commit:** `95978c739b696eb2e43a95f4de45e190b52fedf4`
- **Cổng chạy lại:** `cargo fmt --all -- --check` qua; `cargo clippy --workspace --all-targets -- -D warnings` qua (không cảnh báo); `cargo test --workspace` qua (119 test, 0 trượt); `scripts/lint-core.sh` in `LINT OK`. Chạy trên một bản sao ở /tmp; worktree không bị đổi.
- **Kết luận:** ĐẠT

## Phát hiện

| # | Mức (CHẶN, NÊN SỬA, GHI CHÚ) | File:dòng | Vấn đề | Cách tái hiện |
|---|---|---|---|---|
| 1 | NÊN SỬA | `crates/emberkv-uring/src/conn.rs:232-242` (`Answer::Driver => true`) | Lệch chữ của spec (quyết định agent tự chọn số 1). Theo spec T-2.9, architecture §16 và protocol §5 quy tắc 4, một request "chưa trả lời" là request "đã đưa vào máy" mà response chưa ghi hết. Code tính thêm `HELLO` và khung bị `parse_request` từ chối vào giới hạn, nên kết nối có thể bị ngừng đọc trước khi máy giữ đủ `CONN_PENDING_MAX` request. Cách làm này chặt hơn spec và có lý: nếu không tính, một client không đọc mà gửi dồn `HELLO` hay khung hỏng sẽ làm bộ đệm `out` phình không giới hạn. Bất biến của nghiệm thu 1 (máy nhận ≤ đã ghi + MAX) vẫn đúng, và không có nguy cơ treo vì các trả lời này được ghi ra khi client đọc. Dù vậy, đây là lệch tài liệu mà không có `D-n` hay ghi chú spec (R2, PROCESS §6 dòng cuối). | Đọc code; test đơn vị `driver_answers_count_and_stray_machine_replies_do_not` khẳng định đúng hành vi này. Đề nghị: người quyết; sửa spec (architecture §16, protocol §5) để ghi rằng khung lớp điều khiển tự trả lời cũng tính vào giới hạn, hoặc bỏ phần tính này. |
| 2 | GHI CHÚ | `crates/emberkv-uring/src/driver.rs:601-606` | Quyết định số 7 (EMFILE chưa xử lý). Khi `accept` trả lỗi (EMFILE, ENFILE, ENOBUFS...), driver gắn lại accept ngay. Accept tiếp theo trượt ngay lập tức, nên vòng lặp quay 100% CPU (mỗi vòng còn gọi `tick`) cho tới khi có fd được trả lại. Nó không treo và không sai dữ liệu. Phần code này thuộc T-2.8. | Giảm `ulimit -n` rồi mở kết nối tới khi chạm giới hạn: CPU của luồng driver lên 100%. Nên thêm độ lùi (ví dụ chờ một `IDLE_WAIT` trước khi gắn lại accept sau lỗi) ở một việc sau. |
| 3 | GHI CHÚ | `crates/emberkv-uring/src/driver.rs:264, 758-760` | Quyết định số 4 (giữ mọi `WakeAt`). Cách này khớp `sim.md` mục 2 ("xếp một sự kiện rỗng tại thời điểm đó" cho mỗi `WakeAt`). Nhưng `wakes` lớn không giới hạn nếu máy phát mốc xa trong tương lai ở mỗi `tick`, vì mỗi mốc chỉ bị bỏ khi đồng hồ đã qua nó. Lõi chặng 2 chỉ phát `now + TICK_WAKE_NS` (1 ms), nên tập này luôn nhỏ. Cần xem lại khi chặng sau có mốc dài (hết hạn, checkpoint). | Đọc code: máy giả phát `WakeAt { now + 3600 s }` ở mỗi `tick`, và `wakes.len()` tăng theo số `tick`. |
| 4 | GHI CHÚ | `docs/STATE.md` | Commit không cập nhật `STATE.md` (PROCESS §6 có dòng "STATE.md đã ghi trạng thái mới"). Trên nhánh này `STATE.md` vẫn ở chặng 0, và commit T-2.8 cũng không đụng tới, nên có vẻ quy trình chạy qua đêm ghi trạng thái ở chỗ khác. Ghi lại để người xác nhận. | `git show --stat HEAD` |

## Đã kiểm những gì

- `git log --oneline -5` và `git show 95978c7`. Phạm vi: `sys.rs`, `driver.rs`, `conn.rs`, `tests/flow.rs` nằm trong "Chạm file". `lib.rs` (`pub mod sys`) và `tests/net.rs` thuộc danh sách "luôn thuộc phạm vi". Không chạm `emberkv-core` và `docs/`.
- **R4 và D-21:** commit không đổi `emberkv-core`, và `lint-core.sh` báo OK. Không có I/O, đồng hồ hay số ngẫu nhiên mới nào đi vào lõi.
- **Hợp đồng `sys`:** chữ ký `pub fn now() -> Time` và `pub fn stop_flag() -> io::Result<&'static AtomicBool>` khớp; module là `pub`. `mono_ns` lấy từ `CLOCK_MONOTONIC`, `wall_s` từ `CLOCK_REALTIME`, không kẹp (chỉ bão hoà ở hai đầu của `u32`). Trong `driver.rs` và `conn.rs` không còn lời gọi `libc` nào, chỉ còn hằng (`E*`, `SOCK_CLOEXEC`, `MSG_NOSIGNAL`). `Driver` lấy `Time` từ `sys::now`. `Instant` chỉ còn dùng cho hạn chờ nội bộ, không đưa vào máy.
- **Các khối unsafe và `// SAFETY:`:** tất cả 15 chỗ `unsafe` trong `sys.rs` và `driver.rs` đều có `// SAFETY:` mô tả đúng sự thật:
  - `clock_gettime` nhận con trỏ sống.
  - `zeroed` hợp lệ cho `sigaction`.
  - `sigemptyset` và `sigaction`: con trỏ old-action null là hợp lệ.
  - `TcpStream::from_raw_fd` trên nhánh accept sau `Stopped`: fd mới, đóng đúng một lần.
  - Bộ xử lý tín hiệu chỉ `store` vào một `AtomicBool` tĩnh, không khoá (có `compile_error!` khi thiếu atomic 8 bit), và không đụng errno. Nó an toàn với async-signal.
  - `SA_RESTART` đúng; không có `SA_SIGINFO`, nên chữ ký một tham số là đúng.
  - Các khối unsafe của T-2.8 không đổi về bản chất. Nhánh dồn ứ mới (`arm_recv` từ chối khi `at_limit`, `take_frames` dừng) không đụng bộ đệm đang cho kernel mượn.
- **Dồn ứ:** `unanswered = awaiting + reply_ends.len()`. `take_frames` kiểm `at_limit` trước mỗi khung. Ở giới hạn thì không cắt khung và không gắn `recv`. `on_send` mở lại kết nối (xử lý khung còn trong bộ đệm trước, rồi mới `recv`) khi con số giảm. Một response chỉ được tính là đã trả lời khi `written_bytes` vượt offset cuối của nó, nên đúng định nghĩa "byte cuối đã ghi". Trả lời lạc của máy không được tính, nên không mở thêm chỗ. Test đã kiểm: một kết nối dừng không chặn kết nối khác.
- **WakeAt:** `wait_time` lấy min của `IDLE_WAIT` và mốc sớm nhất; mốc đã qua cho thời gian chờ 0. Mỗi vòng bỏ các mốc ≤ `now` rồi gọi `tick`. Có nhiều mốc thì mốc muộn vẫn còn chờ (test hai mốc 5 ms và 40 ms).
- **Trình tự dừng:** cờ được kiểm sau mỗi lần chờ, và `Shutdown` chỉ được đưa vào máy đúng một lần. Request gặt trong cùng lô vẫn đi trước `Shutdown`, và request tới trong lúc Draining vẫn vào máy. Sau `Stopped`:
  - không đọc nữa, không gọi máy nữa;
  - kết nối mới bị đóng;
  - phần response đã xếp hàng được ghi tiếp tối đa 500 ms.

  Đo trên bản sao: client không đọc thì `run` trả sau khoảng 604 ms kể từ lúc bật cờ, và `Drop` sau đó mất khoảng 2 ms. Ngân sách 2 giây của T-2.10 vẫn dư.
- **Fatal:** `run` trả `Err` có chứa `reason`, và các hành động sau nó không được thực hiện.
- **Đánh giá 7 quyết định:**
  - (1) Xem phát hiện 1.
  - (2) Xả 500 ms sau `Stopped`: hợp lý, nằm trong 1 giây.
  - (3) `Stopped` không có cờ cũng kết thúc `run`: hợp lý, vì architecture §4.2 nói lõi đã `Stopped` thì bỏ qua mọi sự kiện.
  - (4) Xem phát hiện 3.
  - (5) Kiểm cờ sau mỗi lần chờ: độ trễ ≤ `IDLE_WAIT` = 100 ms, đạt.
  - (6) Kết nối bị dừng không được đọc: đúng chữ "ngừng đọc". Hệ quả là client đóng kết nối trong lúc bị dừng chỉ được phát hiện sau khi mở lại. Test thêm X1 xác nhận rằng sau khi máy trả lời, máy vẫn nhận `ConnClosed`.
  - (7) Xem phát hiện 2.
- **Đối chiếu nghiệm thu:**
  - 1: `c1_unanswered_requests_are_capped_until_the_client_reads` dùng payload 8 KiB, 2 000 request. Mỗi mẫu đều kiểm cận trên, dựa trên `/proc/net/tcp`; lúc dừng thì cận này đạt đúng dấu bằng; sau đó client nhận đủ 2 000 trả lời. Hai test phụ cũng kiểm.
  - 2: `c2_…` chạy 20 vòng, kiểm mỗi khoảng nằm trong 5..=50 ms.
  - 3: `c3_…` không có kết nối, đúng một `Shutdown`, `run` trả trong 1 giây sau `Stopped`.
  - 4: `c4_…`.
  - 5: `sys::tests::c5_…`.
  - 6: `c6_…`: SIGTERM và SIGINT bật cờ, tiến trình sống, lần gọi thứ hai trả cùng con trỏ, và một driver dừng được bằng cờ đó.
- **Chập chờn:** chạy `flow` 15 lần liên tiếp, rồi 5 lượt chạy song song (4 tiến trình `flow`, 2 `net` và unit test cùng lúc, trong khi một bản sao khác đang build mutant). Không có lần trượt nào.
- **Test thêm của reviewer (trên bản sao, đã xoá):**
  - X1: client ngắt khi đang bị dừng, sau đó máy trả lời: máy nhận `ConnClosed`.
  - X2: PUT 3 001 byte, khung vắt qua bộ đệm 64 KiB: lúc dừng máy nhận đúng 1 024, sau đó cả 2 000 được trả lời đúng một lần.
  - X3: khoảng 80 000 đến 140 000 SIGTERM gửi dồn vào tiến trình trong khi 16 kết nối gửi dồn 160 000 request: `run` không lỗi vì EINTR, đủ trả lời.

  Mỗi test chạy 5 lần, đều qua.
- **Độ nhạy test (mutant trên bản sao):** 17 trên 18 mutant bị giết:
  - bỏ `at_limit` trong `take_frames`;
  - bỏ mở lại trong `on_send`;
  - đổi `>=` thành `>`;
  - không tính trả lời của driver;
  - tính trả lời lạc;
  - bỏ `request_to_machine`;
  - `wait_time` bỏ qua mốc (giết bởi cả c2 lẫn test hai mốc);
  - chỉ giữ mốc cuối;
  - không bỏ mốc đã qua;
  - không xả sau `Stopped`;
  - xả 3 giây;
  - `Stopped` cần cờ;
  - `Shutdown` lặp;
  - `Fatal` bị bỏ qua;
  - `SA_RESETHAND` thay `SA_RESTART` (tiến trình test bị SIGTERM giết);
  - `IDLE_WAIT` 2 giây;
  - `mono` lấy từ `CLOCK_REALTIME`.

  Mutant sống duy nhất là "gắn lại accept sau `Stopped`", vô hại.

## Chưa kiểm được

- `scripts/check.sh` và `scripts/sim.sh` chưa có trên nhánh, nên chưa chạy cổng chặng hay cổng mô phỏng.
- Chưa chạy dưới Miri hay ASan (io_uring không chạy được dưới Miri). An toàn bộ nhớ chỉ được kiểm bằng mắt và bằng test tích hợp.
- Chưa thử nhánh kernel từ chối `SINGLE_ISSUER | DEFER_TASKRUN` trên máy thật (kernel 6.18 nhận cả hai cờ); nhánh này chỉ có test đơn vị bằng closure.
- Chưa thử EMFILE thật (phát hiện 2 được suy ra từ code).
- `c6` gửi tín hiệu cho cả tiến trình, trong khi các test khác cùng binary chặn ở `read()` có `SO_RCVTIMEO`. Về lý thuyết, tín hiệu rơi vào luồng đó sẽ làm `read` trả EINTR và `expect` hoảng loạn. Thực tế kernel ưu tiên luồng chính (đang chờ futex), và các lượt chạy song song cũng như X3 không lần nào trượt, nên không ghi thành phát hiện.
- Nhánh dựng trên T-2.8 chưa review xong; chỉ phần của T-2.9 được đánh giá.
