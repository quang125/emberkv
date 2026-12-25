# Review T-2.8

- **Commit:** `0b68d64185fa20c7e9f2ef49bbac17dbde5eca7b`
- **Cổng chạy lại:** `cargo fmt --all -- --check` qua. `cargo clippy --workspace --all-targets -- -D warnings` qua. `cargo test --workspace` qua: `emberkv-uring` có 15 unit test và 14 test tích hợp (`tests/net.rs`); các crate khác gồm `emberkv-buf` 6, `emberkv-core` 29, `emberkv-hash` 14, `emberkv-proto` 22. `scripts/lint-core.sh` qua (`LINT OK`). Kernel WSL `6.18.58.1`, cargo `1.101.0`.
- **Kết luận:** ĐẠT

## Phát hiện

| # | Mức (CHẶN, NÊN SỬA, GHI CHÚ) | File:dòng | Vấn đề | Cách tái hiện |
|---|---|---|---|---|
| 1 | NÊN SỬA | [driver.rs:590](crates/emberkv-uring/src/driver.rs:590), [driver.rs:479](crates/emberkv-uring/src/driver.rs:479), [driver.rs:514](crates/emberkv-uring/src/driver.rs:514) | Khi client chỉ đóng chiều ghi (`shutdown(Write)`), driver coi `recv` trả 0 là kết nối đã hết. `close_conn` gọi `shutdown(Both)`, huỷ send đang chạy và bỏ mọi response còn trong hàng. Client nhận một response bị cắt giữa khung. Không sai chữ của INV-22 ("trừ khi kết nối đóng trước"), nhưng client kiểu "gửi hết, đóng chiều ghi, rồi đọc" (như `nc -N`) mất trả lời của những request đã gửi đúng. Nên ngừng đọc khi gặp EOF nhưng vẫn gửi nốt response, rồi mới đóng hẳn, hoặc ghi rõ hành vi này vào `protocol.md`. | Trên bản sao trong `/tmp`, thêm test: gửi `GET huge` (máy giả trả 64 MiB), gọi `shutdown(Write)`, chờ 200 ms rồi đọc tới EOF. Client chỉ nhận 4 157 952 trên 67 108 876 byte, và máy nhận `ConnClosed`. |
| 2 | NÊN SỬA | [driver.rs:546](crates/emberkv-uring/src/driver.rs:546) | Accept lỗi (ví dụ `EMFILE` khi hết fd) thì driver gắn lại accept ngay. Lệnh này lại lỗi ngay, nên vòng lặp quay liên tục, chiếm 100% CPU và gọi `tick` khoảng 1,9 triệu lần mỗi giây, trong khi lúc rảnh chỉ khoảng 9 lần. Dừng vẫn kịp (khoảng 0,3 ms). Nên có độ lùi cho lỗi accept không tạm thời, ví dụ gắn lại ở lượt sau khi đã chờ hết `IDLE_WAIT`. Nhánh lỗi accept chưa có test nào: đột biến "không gắn lại accept khi lỗi" vẫn qua toàn bộ test. | Chạy với `ulimit -n 40` một test mở 200 kết nối không gửi gì, rồi đếm `Seen::Tick` trong 1 giây: đếm được 1 907 973. |
| 3 | NÊN SỬA | [driver.rs:311](crates/emberkv-uring/src/driver.rs:311) | `Driver::local_addr` là hàm `pub` ngoài Hợp đồng. Đánh giá: hàm có ích và vô hại (test dùng cổng 0, T-2.10 cũng sẽ cần biết cổng thật), nên giữ. Nhưng hàm không thuộc hai loại lệch được báo sau theo `PROCESS.md` mục 6. Cần ghi vào Hợp đồng T-2.8 theo thủ tục mục 10.3 (không cần `D-n`). | Đọc khối Hợp đồng ở `docs/stages/stage-2.md` T-2.8: `impl Driver` chỉ có `new` và `run`. |
| 4 | GHI CHÚ | [driver.rs:713](crates/emberkv-uring/src/driver.rs:713) | Phần an toàn bộ nhớ khi drop `Driver` (huỷ bằng `CancelBuilder::any()`, chờ `in_flight` về 0 tối đa 1 s, nếu không thì `mem::forget` các `Conn`) đúng theo phân tích. Nhưng không test nào chứng minh nó. Đột biến "đặt `in_flight = 0`, bỏ bước chờ" và đột biến "bỏ `mem::forget`" đều qua toàn bộ test. ASan cũng không thấy được lỗi kiểu này, vì nó không theo dõi việc kernel đọc hay ghi vào bộ nhớ đã giải phóng. Nên có một test hộp trắng: drop driver khi có send đang bị chặn, rồi kiểm `in_flight == 0` trước khi `conns` bị giải phóng (ví dụ qua một bộ đếm chỉ dùng cho test). | Trên bản sao trong `/tmp`, chèn `self.in_flight = 0;` ở đầu `Drop::drop`: 29 test của `emberkv-uring` vẫn qua. |
| 5 | GHI CHÚ | [driver.rs:448](crates/emberkv-uring/src/driver.rs:448) | `MSG_NOSIGNAL` có trên mọi send, đúng yêu cầu. Bỏ cờ này đi thì test vẫn qua, vì runtime của Rust đặt `SIGPIPE` thành bỏ qua cho cả binary test. Không có cách kiểm rẻ trong `cargo test`; cờ được giữ đúng nhờ review bằng mắt. | Đột biến xoá `.flags(libc::MSG_NOSIGNAL)`: toàn bộ test qua. |
| 6 | GHI CHÚ | [driver.rs:363](crates/emberkv-uring/src/driver.rs:363), [driver.rs:387](crates/emberkv-uring/src/driver.rs:387) | Phần `# Safety` của `push` đòi "mọi fd mà lệnh nêu tên phải còn mở tới khi gặt completion". `// SAFETY:` của `arm_accept` nói listener chỉ đóng "sau khi `Drop` đã chờ xong hoặc đã huỷ". Ở nhánh `Drop` hết 1 s mà vẫn còn lệnh, listener vẫn bị đóng trong khi accept có thể còn ở kernel. Không gây UB: accept không dùng bộ nhớ của tiến trình, và io_uring giữ tham chiếu tới file. Câu chữ của chú thích chỉ chặt hơn thực tế; nên sửa cho khớp. | Đọc `Drop::drop`: `mem::forget` chỉ giữ `conns`; `listener` vẫn bị drop theo trường. |
| 7 | GHI CHÚ | [driver.rs:532](crates/emberkv-uring/src/driver.rs:532) | Khi `complete` trả `Err` giữa chừng, các completion còn lại của lô bị bỏ, dù `in_flight` đã trừ cả chúng. Bộ nhớ vẫn an toàn: cờ `*_in_flight` còn bật chỉ làm `Conn` bị giữ lâu hơn. Nhưng nếu gọi lại `run` sau `Err`, kết nối đó không bao giờ đọc hay ghi tiếp, và fd của một accept thành công trong lô bị rò. Hiện `Err` coi như kết thúc nên chưa cần sửa; nên ghi trong doc của `run`. | Đọc `reap`: `break` ở lỗi đầu tiên, rồi `done.clear()`. |
| 8 | GHI CHÚ | [conn.rs:186](crates/emberkv-uring/src/conn.rs:186) | Sau một response lớn, `wbuf` và `out` giữ nguyên dung lượng (`clear` không trả bộ nhớ, `swap` luân phiên hai bộ đệm), nên một kết nối từng nhận 64 MiB giữ 64 MiB tới khi đóng. `rbuf` thì đã co lại về `READ_BUF_INIT`. Đây là chuyện hiệu năng, không phải đúng sai. | Đọc `send_window` và `queue_response`. |

## Đã kiểm những gì

- Đọc `AGENTS.md`, `PROCESS.md` mục 6 và 7 (thêm 10.3), spec T-2.8 cùng quy ước chung của chặng 2, `architecture.md` mục 2, 3, 4.1 đến 4.3 và 16, `protocol.md` mục 1 đến 5, INV-22 và INV-23 trong `invariants.md`, `sim.md` mục 6.6, D-21. Đọc `git log --oneline -5` và `git show` commit T-2.8. Commit chỉ chạm ba file trong "Chạm file", cộng `Cargo.toml` (thêm `io-uring = "0.7"` và `libc = "0.2"`, đúng bảng mục 2), dòng `mod`/`pub use` trong `lib.rs`, và `Cargo.lock`. Không chạm `emberkv-core`, nên R4 vẫn giữ (D-21: không có I/O, đồng hồ hay số ngẫu nhiên nào mới trong lõi; `lint-core.sh` qua).
- Hợp đồng: `Driver::new` và `Driver::run` đúng chữ ký. `Driver` là `!Send`/`!Sync` nhờ `PhantomData<*mut ()>`, nên `new`, `run` và `Drop` bắt buộc chạy cùng một luồng với `SINGLE_ISSUER`. Ring mở với `SINGLE_ISSUER | DEFER_TASKRUN`, kernel từ chối thì mở lại không cờ và in cảnh báo (`open_ring_with` có unit test cho cả hai nhánh; nhánh thật không chạy được vì kernel 6.18 nhận cờ). Vòng lặp đi đúng bốn bước, `tick` được gọi mỗi lượt kể cả khi lượt đó không có sự kiện. `Reply` được đổi theo bảng trạng thái (`Value` và `Stats` thành `OK` kèm payload); có unit test cho đủ 11 biến thể và test qua TCP thấy đủ 9 mã trạng thái. `HELLO` do driver trả bằng `hello.encode`. Khung lỗi được trả thẳng mã của `parse_request`. `Fatal` đóng đúng kết nối đó. `ConnClosed` phát đúng một lần cho mỗi kết nối, nhờ cờ `closing`. `Read`/`Write`/`Sync`/`Trim` làm `run` trả `Unsupported`; `WakeAt`/`Stopped`/`Fatal` bị bỏ qua. `Time` lấy bằng `std::time`, không kẹp, `mono_ns` không giảm. Bảy tiêu chí nghiệm thu đều có test tương ứng (`c1` đến `c7`), và mỗi test kiểm đúng điều tiêu chí đòi.
- An toàn bộ nhớ io_uring, đọc từng khối `unsafe` và từng `// SAFETY:`:
  - Cửa sổ của recv (phần đuôi trống của `rbuf`) và của send (phần chưa gửi của `wbuf`) nằm trên heap, nên không di chuyển khi `Conn` bị dời trong `BTreeMap`.
  - Các thao tác có thể làm dời hay giải phóng bộ đệm (`compact`, `resize`, `shrink_if_large`, `swap`) chỉ chạy khi cờ `*_in_flight` tương ứng đã tắt. Response mới luôn ghi vào `out`, tách khỏi `wbuf`.
  - Cờ được bật trước `push` và trả lại nếu `push` lỗi. Lỗi của `push` chỉ đến từ `submit()`, lúc entry chưa vào hàng.
  - `Conn` (và fd của nó) chỉ bị drop khi `idle()`.
  - Lệnh huỷ dùng `user_data` chứ không dùng fd, và mã kết nối không bao giờ dùng lại, nên khi fd được tái dùng thì lệnh huỷ cũ không chạm được kết nối mới.
  - `in_flight` khớp số lệnh thật: mỗi SQE có đúng một CQE, kể cả lệnh huỷ, và driver không dùng lệnh multishot.
  - Đọc thêm `io-uring 0.7.17` (`submit_and_wait`, `submit_with_args`) để xác nhận cờ `GETEVENTS` và cách chạy deferred task work.
- Cố phá, mọi thử nghiệm làm trong bản sao `/tmp`:
  - 3 000 kết nối đồng thời, mỗi kết nối 4 request, để CQ (2 048 chỗ) có thể tràn: đủ trả lời và đủ `ConnClosed`.
  - 200 vòng đóng kết nối khi send 64 MiB đang chạy, xen với kết nối mới (fd bị tái dùng): đúng hết.
  - Drop driver khi 8 send đang bị chặn: drop xong trong 40 đến 53 ms.
  - Sau 300 kết nối đóng giữa chừng (một nửa đang gửi dở, một nửa bị đóng vì `frame_len` sai): không rò fd (8 trước, 8 sau).
  - Half-close (phát hiện 1) và accept `EMFILE` (phát hiện 2).
  - 1 000 request PUT 8 KiB gửi dồn rồi client đóng: server không hoảng loạn.
- Lỗi chập chờn: chạy `cargo test -p emberkv-uring` 30 lần ở bản release và 30 lần ở bản debug, rồi 10 đợt mỗi đợt 16 tiến trình test song song (12 bản `net`, 4 bản unit, release). Không lần nào trượt.
- ASan: chạy `RUSTC_BOOTSTRAP=1 RUSTFLAGS=-Zsanitizer=address cargo test -p emberkv-uring --target x86_64-unknown-linux-gnu` trên toolchain stable có sẵn (đã kiểm binary có ký hiệu `__asan_report`). 29/29 test qua, không có báo cáo nào.
- Độ nhạy của test, với 22 đột biến trên bản sao. Bị test bắt:
  - `IDLE_WAIT` thành 1 500 ms (`c7`);
  - bỏ `tick`;
  - không gửi tiếp sau send ngắn (`reply_queued_behind_a_send_in_flight_goes_out`);
  - bỏ cả `shutdown` lẫn lệnh huỷ trong `close_conn`, hoặc drop `Conn` khi lệnh còn trong kernel (`closed_connection_with_a_blocked_send_is_dropped`);
  - đưa `HELLO` vào máy;
  - không trả khung lỗi;
  - `Fatal` không đóng kết nối;
  - bỏ `ConnClosed`;
  - đổi ánh xạ `Stats` hay `Value`;
  - luôn mở ring không cờ;
  - bỏ `compact` hoặc `shrink`;
  - không gắn lại recv;
  - `READ_BUF_MAX - 1`.

  Không bị bắt: bỏ `MSG_NOSIGNAL` (phát hiện 5); bỏ riêng `shutdown` hoặc riêng lệnh huỷ (hai cơ chế dự phòng cho nhau, chấp nhận được); bỏ bước chờ hoặc `mem::forget` trong `Drop` (phát hiện 4); không gắn lại accept khi lỗi (phát hiện 2).
- Worktree `/home/a/code/wt/T-2.8` không bị sửa (`git status` sạch). Bản sao `/tmp` đã xoá.

## Chưa kiểm được

- `scripts/check.sh` và `scripts/sim.sh` chưa có trên nhánh này.
- Valgrind không cài. Toolchain nightly không có (ASan chạy được nhờ `RUSTC_BOOTSTRAP` trên stable, nhưng không có `-Zbuild-std`, nên thư viện chuẩn không được dò). ASan và Valgrind đều không thấy được việc kernel đọc hay ghi vào bộ nhớ đã giải phóng, nên an toàn của bộ đệm cho kernel mượn ở đây được kiểm bằng phân tích và đột biến chứ không bằng công cụ.
- Nhánh lùi khi kernel từ chối `SINGLE_ISSUER | DEFER_TASKRUN` chỉ được kiểm qua `open_ring_with` với closure giả. Kernel 6.18 của WSL nhận hai cờ nên không chạy được nhánh thật.
- `docs/STATE.md` trên nhánh vẫn ghi chặng 0 và không có dòng T-2.8. Có vẻ trạng thái được ghi ở nhánh khác, nên phiên này không đối chiếu mục "STATE.md đã ghi trạng thái mới" của `PROCESS.md` mục 6.

# Review T-2.8

- **Commit:** `0328935681e174777d1db21694b21faf53009255` (lần 2; gồm cả `f8ea6f5`)
- **Cổng chạy lại:** `scripts/check.sh` qua (`CHECK OK`; fmt, clippy, test, `LINT OK`); `emberkv-uring` có 20 unit test và 20 test tích hợp qua, 1 test `ignored` là phần tiến trình con của `accept_pauses_on_fd_shortage_and_recovers`. `scripts/sim.sh quick` qua (`SIM OK 0`; script ở nhánh này mới chỉ chạy `--regressions`). Kernel `6.18.58.1`, cargo `1.101.0`.
- **Kết luận:** ĐẠT

## Phát hiện

| # | Mức (CHẶN, NÊN SỬA, GHI CHÚ) | File:dòng | Vấn đề | Cách tái hiện |
|---|---|---|---|---|
| 1 | NÊN SỬA | [driver.rs:575](crates/emberkv-uring/src/driver.rs:575), [driver.rs:826](crates/emberkv-uring/src/driver.rs:826), [driver.rs:1148](crates/emberkv-uring/src/driver.rs:1148) | Code đúng, nhưng test chưa chứng minh được "bộ đệm sống tới khi lệnh hoàn tất". `DropRecord` chỉ ghi bộ đếm `in_flight` và biến `leak`, không ghi lúc các `Conn` thật sự bị giải phóng. Ba đột biến giải phóng bộ đệm sớm vẫn qua toàn bộ test, kể cả nghiệm thu 8 và ba test hộp trắng mới. Tiêu chí 8 theo câu chữ (không treo, không hoảng loạn, có `// SAFETY:`) vẫn đạt, nên không CHẶN. Nên có một dấu chỉ dùng cho test, gắn vào từng `Conn`, để biết `Conn` được giải phóng lúc nào và khi đó còn lệnh nào trong kernel. | Trên bản sao trong `/tmp`, từng cái một: (a) chèn `self.conns.clear();` ngay trước `let deadline` trong `Drop::drop`; (b) xoá dòng `mem::forget`; (c) bỏ `&& c.idle()` trong `remove_if_done`. Cả ba: `cargo test -p emberkv-uring` vẫn qua. |
| 2 | GHI CHÚ | [driver.rs:669](crates/emberkv-uring/src/driver.rs:669) | Sau khi nhận EOF, driver không còn lệnh nào trên kết nối cho tới khi có response. Vì vậy client đóng hẳn (không chỉ đóng chiều ghi) khi còn nợ phản hồi thì chỉ được phát hiện lúc gửi response. Nếu máy không bao giờ trả lời thì fd bị giữ mãi và `ConnClosed` không tới. Máy đúng INV-22 luôn trả lời nên không sai Hợp đồng, và `Driver` không treo. Nên nhớ điều này khi làm T-2.9 và khi lệnh phải chờ SSD. | Máy giả giữ mọi response; 50 client gửi 1 request rồi `drop`. Sau 0,5 s: 0 `ConnClosed`, số fd từ 8 lên 58. Cho máy trả lời: đủ `ConnClosed`, fd về 8. Nếu client đóng bằng RST khi `recv` còn chờ thì kết nối được đóng ngay. |
| 3 | GHI CHÚ | [net.rs:964](crates/emberkv-uring/tests/net.rs:964) | `accept_shortage_child` giả định hai fd trống thấp nhất nằm liền nhau (`lowest_free + driver_fds`). Tiến trình chạy test mà thừa hưởng một fd nằm ngay sau fd trống đầu tiên thì `Driver::new` lỗi `EMFILE` và test trượt oan. | `(exec 4</dev/null; cargo test -p emberkv-uring --test net accept_pauses)`: trượt với `Driver::new: Os { code: 24 }`. |
| 4 | GHI CHÚ | [conn.rs:87](crates/emberkv-uring/src/conn.rs:87) | Trong `drained()`, điều kiện `!has_unsent()` chưa có test nào bắt. Nó cần khi một send ngắn và EOF tới trong cùng một lô. Điều kiện `!send_in_flight` là thừa, vì `has_unsent()` đã bao cả send đang chạy; vô hại. Nên thêm unit test cho `drained()` trong `conn.rs`. | Bỏ `!has_unsent()`: toàn bộ test qua, kể cả test riêng với 400 kết nối đóng một chiều. |
| 5 | GHI CHÚ | [driver.rs:432](crates/emberkv-uring/src/driver.rs:432), [driver.rs:361](crates/emberkv-uring/src/driver.rs:361), [driver.rs:1044](crates/emberkv-uring/src/driver.rs:1044) | Ba chỗ chữ chưa khớp. (a) `// SAFETY:` của `arm_accept` nói `Drop` nộp mọi entry trước khi các trường bị drop; ở nhánh `break` vì lỗi không tạm thời thì entry có thể chưa được nộp. Vô hại: entry không nộp thì kernel không bao giờ thấy. (b) Doc của `run` chưa nói rằng sau `Err`, fd của một accept thành công trong phần lô bị bỏ sẽ rò tới khi tiến trình thoát. (c) Chú thích của `closed_connection_with_a_blocked_send_is_dropped` nay nằm trên hàm phụ `driver_with_blocked_send`. | Đọc code. |
| 6 | GHI CHÚ | [stage-2.md](docs/stages/stage-2.md) | `local_addr` đã vào Hợp đồng, đúng yêu cầu của lần 1. Nhưng việc sửa spec nằm trong commit `T-2.8:`, không phải commit `docs:`, và `STATE.md` không có câu hỏi kèm câu trả lời như `PROCESS.md` mục 10.3 đòi. | `git show --stat f8ea6f5`; `docs/STATE.md` mục "Câu hỏi mở". |
| 7 | GHI CHÚ | [net.rs:100](crates/emberkv-uring/tests/net.rs:100), [driver.rs:1040](crates/emberkv-uring/src/driver.rs:1040) | Các test dùng response 64 MiB có thể trượt vì hết hạn chờ khi máy quá tải. Trong 5 đợt chạy 32 tiến trình song song, đợt 1 trượt 32/32 và đợt 2 trượt 15/32, ba đợt sau không trượt; chạy lại 3 đợt nữa thì 0/96. Chỉ test dùng 64 MiB trượt. Suy đoán: tiến trình kẹt lúc cấp phát 64 MiB, vì ở `half_closed_client_gets_every_reply` máy giả chưa kịp ghi nhận request (nó tạo giá trị 64 MiB trước khi ghi). Không thấy dấu hiệu lỗi ở driver, nhưng chưa tái hiện lại được để khẳng định. | Chạy đồng thời 16 bản `net` và 16 bản unit test (release) khi máy đang bận việc khác. |

## Đã kiểm những gì

- **Phạm vi:** đọc `AGENTS.md`, `PROCESS.md` mục 6, 7, 8, 10, spec T-2.8 và T-2.9, `architecture.md` mục 3, 4.3, 16, `protocol.md` mục 1 đến 6, báo cáo lần 1, và toàn bộ `driver.rs`, `conn.rs`, `net.rs`. Hai commit chỉ chạm ba file của việc và một dòng trong `stage-2.md`. Không chạm `emberkv-core`, nên R4 và D-21 giữ nguyên.
- **Đối chiếu phát hiện lần 1:**
  - 1 (đóng một chiều): đã sửa, có ba test.
  - 2 (accept quay vòng): đã sửa, có test tiến trình con.
  - 3 (`local_addr`): đã vào Hợp đồng; xem phát hiện 6. Hàm có ích và vô hại, nên giữ.
  - 4 (test cho `Drop`): sửa một phần; xem phát hiện 1.
  - 6 và 7 (câu chữ): đã sửa; còn chi tiết nhỏ ở phát hiện 5.
  - 5 (`MSG_NOSIGNAL` không có test) và 8 (bộ đệm ghi không co lại): giữ nguyên, chấp nhận được. Cờ vẫn có trên mọi send.
- **Hợp đồng và nghiệm thu:** chữ ký ba hàm đúng. Tiêu chí 1 đến 7 có test `c1` đến `c7`; tiêu chí 8 có `dropping_the_driver_with_reads_in_flight_is_safe` (64 kết nối, 100 vòng) và bản hộp trắng. Lập luận "có response thì `recv` đã ở kernel" trong test 8 đúng, vì `recv` được đẩy vào hàng trước send. `SO_REUSEADDR` có hai test, cả hai trượt khi tắt cờ.
- **An toàn bộ nhớ (đọc code):** từng ý trong `// SAFETY:` của `arm_recv` và `arm_send` đúng với code: cờ in-flight chặn việc dời hay co bộ đệm, `Conn` chỉ rời map khi `idle()`, `run` trả sớm hoặc hoảng loạn thì map còn nguyên, `Drop` chờ `in_flight` về 0 hoặc `mem::forget`. Lệnh huỷ dùng `user_data`, mã kết nối không dùng lại, nên fd tái dùng không bị ảnh hưởng.
- **Cố phá (test thêm trong `/tmp`), tất cả đúng:**
  - 64 kết nối đóng một chiều mà máy không bao giờ trả lời: `run` dừng sau 100 ms, drop mất 1 ms.
  - Máy hoảng loạn khi 32 kết nối đang mở, có send 64 MiB đang chạy, 20 vòng: `Drop` luôn xong dưới 0,9 s.
  - `run` trả `Err` khi 64 kết nối đang mở, client gửi thêm, 20 vòng: không treo.
  - `HELLO`, request hợp lệ, khung lỗi và nửa khung trong một lần gửi rồi đóng chiều ghi, 200 vòng: đủ 4 response rồi mới đóng.
  - Đóng một chiều rồi đóng hẳn khi send 64 MiB đang bị chặn, 30 vòng: không rò fd, mỗi kết nối đúng một `ConnClosed`.
  - 400 kết nối đóng một chiều với 60 đến 259 response 8 KiB mỗi kết nối: đủ response.
  - 60 kết nối khi server chỉ còn vài fd: tất cả được phục vụ dần, `tick` 72 đến 136 lần, không quay vòng.
- **Chạy lặp:** 10 vòng debug và 10 vòng release nối tiếp, không trượt lần nào. Chạy song song: xem phát hiện 7.
- **ASan** (`RUSTC_BOOTSTRAP=1`, `-Zsanitizer=address`): không có lỗi truy cập bộ nhớ. LeakSanitizer chỉ báo rò ở `drop_leaks_buffers_when_an_operation_never_completes` (67 175 836 byte), là phần cố ý `mem::forget`; bỏ test đó ra thì sạch.
- **Độ nhạy, 17 đột biến:**
  - Bị bắt (11): đóng ngay khi EOF; không nghỉ accept; nghỉ mà không gắn lại; bỏ `EMFILE` khỏi danh sách; `drained` bỏ qua response còn nợ; không đóng sau send cuối; không đóng khi EOF mà không nợ gì; không giảm `awaiting_replies`; `Drop` đặt `in_flight = 0`; `Drop` không huỷ lệnh; tắt `SO_REUSEADDR`.
  - Không bị bắt (6): ba cái ở phát hiện 1; hai cái ở phát hiện 4; bỏ `shutdown` trong `Drop` (lệnh huỷ đã đủ, chấp nhận được).
- Worktree `/home/a/code/wt/T-2.8` không bị sửa. Các bản sao trong `/tmp` đã xoá.

## Chưa kiểm được

- Valgrind và toolchain nightly không có. ASan không thấy được việc kernel đọc hay ghi vào bộ nhớ đã giải phóng, nên phần này dựa vào đọc code.
- Nhánh lùi khi kernel từ chối hai cờ chỉ được kiểm qua closure giả; kernel này nhận cả hai cờ.
- Nguyên nhân các lần trượt ở phát hiện 7 chỉ là suy đoán; không tái hiện lại được.
- `ENFILE`, `ENOBUFS`, `ENOMEM` khi accept chỉ được kiểm qua hàm phân loại, không gây lỗi thật.
