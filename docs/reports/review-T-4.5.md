# Review T-4.5

- **Commit:** `b379ab0`. Phạm vi `git show b379ab0` (chỉ `crates/emberkv-uring`).
- **Cổng chạy lại:** không chạy lại toàn bộ, theo yêu cầu (tác giả đã chạy qua). Test của `--lib`, `--test file`, `--test flow` có chạy lại làm mốc cho mutant, đều qua.
- **Kết luận:** T-4.5 ĐẠT. Không có `CHẶN`.

## Phát hiện

| # | Mức (CHẶN, NÊN SỬA, GHI CHÚ) | File:dòng | Vấn đề | Cách tái hiện |
|---|---|---|---|---|
| 1 | NÊN SỬA (có từ trước T-4.5) | [driver.rs:679](crates/emberkv-uring/src/driver.rs:679) | `push` (đường socket) coi `EAGAIN` và `EBUSY` của `submit` là lỗi chết: `run` trả `Err`, cả shard dừng. Đường file (`try_push`) thì để lại vòng sau. Trên kernel đang dùng tôi không làm `submit` trả hai lỗi này được, kể cả khi hàng hoàn tất tràn, nên đây là lỗ hổng phòng thủ, không phải lỗi gặp khi tải cao. Xem "Nghi ngờ về `Driver::push`". | Tiêm lỗi: nối `push` vào `submit_full_queue`, ring 4 ô, 20 kết nối cùng gửi 1 byte: `run` trả `Err` (mã 11 và 16) sau dưới 1 ms. |
| 2 | NÊN SỬA (test) | [driver.rs:708](crates/emberkv-uring/src/driver.rs:708), [driver.rs:1995](crates/emberkv-uring/src/driver.rs:1995) | Không test nào kiểm `in_flight` sau khi `try_push` đẩy được ở lần thứ hai (sau khi nhường chỗ). `Drop` dựa hẳn vào số này để quyết định giải phóng bộ đệm; đếm thiếu ở đây là kernel ghi vào vùng nhớ đã giải phóng. Code hiện nay đúng. Sửa: thêm `assert_eq!(d.in_flight, in_flight + 4)` sau lần `submit_files` cuối của `full_ring_leaves_file_operations_for_the_next_turn`. | Mutant m2 (chỉ tăng `in_flight` khi lần đẩy đầu thành công): mọi test có sẵn vẫn qua. Test tải ngẫu nhiên trên ring 8 ô của tôi bắt được. |
| 3 | NÊN SỬA (test) | [driver.rs:2185](crates/emberkv-uring/src/driver.rs:2185) | Luật "không thử lại lệnh file nào" chỉ có test cho `Write`. Sửa: thêm `Read` và `Sync` vào `failed_write_is_reported_and_not_retried`. | Mutant m5 (`Read` gặp `EINTR`, `EAGAIN`, `ECANCELED` thì nộp lại, không báo máy): sống sót. |
| 4 | NÊN SỬA | [file.rs:232](crates/emberkv-uring/src/file.rs:232) | Khúc `Trim` được chờ gần nhất nhảy lên trước các khúc được chờ từ trước (vào sau ra trước). Nếu hàng `Trim` còn dồn và liên tục có `Trim` rồi `Write` mới, `Write` cũ nhất có thể chờ rất lâu; nếu nó là lô bền thì mọi lệnh bền chờ theo. Không phải deadlock: số `Write` chờ của lõi có giới hạn. Đúng chữ hợp đồng ("đưa lên đầu hàng") nên không `CHẶN`. Sửa: chèn sau các khúc đã có `Write` chờ, để các khúc được chờ giữ thứ tự tới. | Test trên `FileOps`: 4 khúc đang chạy, mỗi bước thêm một `Trim` và một `Write` chạm nó rồi cho một khúc xong. Sau 1.000 bước, khúc mà `Write` đầu tiên chờ vẫn chưa được nộp. |
| 5 | GHI CHÚ | [driver.rs:549](crates/emberkv-uring/src/driver.rs:549), [driver.rs:611](crates/emberkv-uring/src/driver.rs:611) | Nếu `open` phát `Stopped`, `run` vẫn đi hết một vòng và gọi máy sau `Stopped`. Lõi hiện nay chưa thấy đường nào phát `Stopped` lúc mở. Sửa gọn: `run` xét `self.stopped` ở đầu. | Test: `open` phát `Stopped`, cờ dừng đã bật: máy bị gọi thêm 2 lần. |
| 6 | GHI CHÚ | [file.rs:199](crates/emberkv-uring/src/file.rs:199) | Bộ đệm đọc được cấp lúc xếp hàng, không phải lúc nộp. Hàng không có giới hạn, nên các `Read` còn chờ đã chiếm RAM: ước tính khoảng 12 MiB cho mỗi kết nối gửi dồn 1.024 GET value lớn. Hết RAM thì `AlignedBuf::zeroed` dừng tiến trình, không thành `Err`. Có thể cấp trong `start_next`. | Đọc code. |
| 7 | GHI CHÚ (cho các việc của lõi) | [file.rs:274](crates/emberkv-uring/src/file.rs:274) | Lớp này chỉ giữ `Write` phát **sau** `Trim`, đúng hợp đồng. `Trim` phát sau một `Write` hoặc `Read` chưa xong thì chạy lẫn với nó, và khúc `Trim` còn được nộp trước hàng `Read`, `Write`. Lõi phải chờ mọi I/O của segment xong trước khi `Trim` nó. `architecture.md` mục 16 viết rộng hơn ("một `Write` có vùng chạm một `Trim` như vậy"); nên thêm chữ "phát trước nó". | Đọc code. |
| 8 | GHI CHÚ (test) | [sys.rs:163](crates/emberkv-uring/src/sys.rs:163), [driver.rs:220](crates/emberkv-uring/src/driver.rs:220), [driver.rs:597](crates/emberkv-uring/src/driver.rs:597), [driver.rs:624](crates/emberkv-uring/src/driver.rs:624) | Bốn chỗ hợp đồng nêu mà không test nào giữ: `allocate` gọi lại khi `EINTR`; cờ `DATASYNC`; nộp file ngay sau `reap`; không nộp thêm `Trim` trong `finish_sends`. Không chỗ nào ảnh hưởng tính đúng của dữ liệu. | Mutant m4, m7, m9, m8: sống sót. |

## Nghi ngờ về `Driver::push`

- **Có tới được không:** ring chung với file làm hàng nộp đầy thường xuyên hơn (tối đa 516 lệnh file một lượt), nên `push` gọi `submit` nhiều hơn. Nhưng tôi không tạo được lỗi thật trên kernel 6.18:
  - Ring 8 ô, 16.000 lệnh rỗng, hàng hoàn tất tràn (`cq_overflow` bật): 2.000 lần `submit`, 0 lỗi, đủ 16.000 hoàn tất.
  - Driver thật với ring 8 ô, 300 kết nối, 120.000 GET, mỗi GET một lần đọc file: `run` trả `Ok`, đủ trả lời.
- Theo trí nhớ của tôi về mã kernel, `submit` trả `EBUSY` khi tràn chỉ có ở kernel cũ hơn 6.1 (D-5 đòi từ 6.1), và `EAGAIN` chỉ còn khi kernel không cấp được bộ nhớ cho lệnh nào. Tôi chưa đối chiếu với mã nguồn 6.1.
- **Cách sửa:** không trả `Ok(false)` như đường file, vì nơi gọi (`arm_accept`, `arm_recv`, `arm_send`, `close_conn`) sẽ quên mất lệnh.
  - Thêm vào `Driver` một hàng FIFO `backlog: VecDeque<squeue::Entry>`. `push` gặp lỗi thoáng qua, hoặc khi hàng này chưa rỗng, thì cất entry vào đó và trả `Ok`.
  - Đầu mỗi vòng, trước `submit_files`, đẩy hàng này vào ring theo thứ tự. Lệnh huỷ vì vậy vẫn đi sau lệnh nó huỷ.
  - Cờ `recv_in_flight`, `send_in_flight` giữ nguyên, nên `Conn` và fd vẫn sống. `in_flight` chỉ tăng khi entry thật sự vào ring. `Drop` xoá hàng này trước khi chờ.
  - `finish_sends` cũng phải đẩy hàng này. Lệnh huỷ trong `Drop` cần thử lại trong vòng chờ, vì thiếu nó thì accept không bao giờ xong và `Drop` luôn rò bộ đệm.

## Các điểm đã soát kỹ

- **Chủ của bộ đệm:** `FileOp` vào bảng trước khi con trỏ được lấy. Mục chỉ rời bảng ở `finish` (sau khi hoàn tất được lấy) hoặc `put_back` (kernel chưa thấy). Dời mục trong `BTreeMap` không dời vùng nhớ của `AlignedBuf`. `Rc` trong `FileOp` ngăn máy sửa bộ đệm chung.
- **Các đường kết thúc:** `Fatal`, `Stopped`, lỗi giữa lượt `reap` và panic đều để nguyên bảng tới `Drop`. Lượt `reap` bị cắt giữa chừng đã trừ đủ `in_flight`, và những lệnh đó kernel đã xong. Hết giờ chờ thì rò cả `conns` lẫn `files`.
- **Số thứ tự:** không dùng lại, hết số là lỗi, nên không có hoàn tất nào rơi vào mục mới.
- **fd:** `file` không bị thay và đóng sau ring. Entry chưa nộp khi ring đóng thì kernel không bao giờ thấy; lệnh đã nộp giữ tham chiếu riêng tới file.
- **`Write` chạm `Trim`:** tính cả khúc ở kernel lẫn khúc trong hàng, chờ đủ mọi khúc, và được thả kể cả khi `Trim` lỗi. `Trim` phát sau không giữ `Write` phát trước, nên không có vòng chờ. `put_back` trả khúc về đầu hàng.
- **`Sync`:** lõi chỉ phát khi đã có mọi `WriteDone` cần thiết, nên việc nó vượt `Write` đang bị giữ là an toàn.
- **Kết quả:** chỉ đúng độ dài mới là thành công; ghi thiếu, kể cả 0 byte, là `EIO`; mọi số âm là lỗi; không có đường thử lại.
- **Căn hàng và khoảng:** offset, độ dài, địa chỉ, cửa sổ, giới hạn `i64` và `u32` đều được kiểm trước khi nộp.
- **`O_DIRECT`:** chỉ mở lại khi lỗi là `EINVAL` và `allow_buffered` bật; lỗi khác đi qua nguyên vẹn.

## Đã kiểm những gì

- **Tải ngẫu nhiên trên file thật (ext4, `O_DIRECT`):** 209.051 lệnh có trả lời (`Read`, `Write` cửa sổ chung, `Sync`) và 1.626 `Trim`, trên ring 1.024 ô và ring 8 ô. Máy thử ghi ngay vào vùng vừa `Trim` và so nội dung mỗi lần đọc với lần ghi cuối. Không sai byte nào. Cuối cùng bảng lệnh và ba hàng chờ rỗng, `in_flight` bằng 1 (accept), số mục giải phóng bằng số lệnh đã đẩy, không mục nào được giải phóng sớm.
- **11 mutant:** test có sẵn bắt 5 (bỏ khúc `Trim` trong hàng khi xét chạm; `Drop` không rò `files`; nuốt lỗi `EINTR` của `Sync`; `Write` được thả mất chỗ trong thứ tự; `Drop` thôi chờ khi gặp lỗi thoáng qua). Sáu cái sống sót: m2 (phát hiện 2), m5 (phát hiện 3), m4, m7, m8, m9 (phát hiện 8).

## Chưa kiểm được

- Kernel 6.1: máy chỉ có 6.18.
- `EAGAIN` thật từ `submit`: chỉ có kết quả với lỗi tiêm.
- Bản đủ vòng của nghiệm thu 6 (1.000 vòng) và 8 (100 vòng): không chạy lại.
- Lỗi đĩa thật (`EIO` từ thiết bị): chỉ kiểm qua hàm đổi kết quả và `/dev/full`.
