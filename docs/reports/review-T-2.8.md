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
