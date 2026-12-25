# Review T-4.2

- **Commit:** `98e5a52` (T-4.2). Phạm vi `git show 98e5a52`; T-4.1 (`413baa7`) chỉ xem ở chỗ T-4.2 dựa vào.
- **Cổng chạy lại:** không chạy lại, theo yêu cầu (tác giả đã chạy qua).
- **Kết luận:** ĐẠT. Không có `CHẶN`.

## Phát hiện

| # | Mức (CHẶN, NÊN SỬA, GHI CHÚ) | File:dòng | Vấn đề | Cách tái hiện |
|---|---|---|---|---|
| 1 | NÊN SỬA (test) | `crates/emberkv-core/src/recover.rs`, `walk`, nhánh `Ok(false)` | Không test nào giữ luật "mỗi segment D0 được đọc lại nhiều nhất một lần" khi việc duyệt đã dừng chờ một `Read` xác minh. Code hiện đúng. | Lỗi cấy D: thêm `r.reread = false` lúc đặt `paused`. Sống qua unit test, `stage3_recover`, `stage4_verify`, `stage4_get`, 1.000 seed `durable-basic` và 1.000 seed test ngẫu nhiên của tôi. Test đề xuất 1 bắt được (`read_retries` 2 thay vì 1). |
| 2 | NÊN SỬA (test) | `recover.rs`, `apply` | Hợp đồng đòi xét `REPLAY_READS_MAX` trước khi cập nhật bộ đếm, nhưng chỉ `recover_replayed` được kiểm, còn số liệu của segment thì không. `check_records` cũng không so `rec_total` với số bản ghi khi segment còn ảnh (`skip_cold` có so). Code hiện đúng. | Lỗi cấy F: gọi `segs.replayed` trước phép kiểm giới hạn. Sống qua mọi thứ như dòng 1; `rec_total` của segment cuối là 1145 thay vì 701. Test đề xuất 2 bắt được. |
| 3 | GHI CHÚ (tài liệu, cần `D-n` nếu đổi) | `architecture.md` mục 9.3, ba quy tắc cuối; `ops.rs`, `verify_read_done` | Đã có ứng viên khớp key thì theo INV-8 ứng viên hỏng là key khác, vậy mà ô của nó vẫn bị gỡ khi bản khớp nằm nguội. Khi bản khớp nằm trong RAM thì ô được giữ. Hệ quả: key khác, đã xác nhận, trả `NOT_FOUND` thay vì giữ ô (GET lại đọc được, hoặc `ERR_CORRUPT`). Chỉ xảy ra khi đọc hỏng hai lần. Code làm đúng hợp đồng. Đề nghị giữ ô trong cả hai trường hợp. | Hai key trùng tag, cùng nguội; PUT key 2, hai lần đọc key 1 đều lỗi: GET key 1 trả `NOT_FOUND`, mở lại kho thì value cũ hiện lại. Cùng lỗi mà bản khớp nằm trong RAM: value còn nguyên. Đã chạy. |
| 4 | GHI CHÚ | `check.rs`, `check_waiting_writes`, `verify_reads_counted` | Phép kiểm mới báo `INV-17`, nhưng INV-17 nói về commit và `SyncDone`, không nói về số lần đọc xác minh. Nhánh `Pending::Replay` không bao giờ có tác dụng, vì `check_invariants` trả `Ok` ngay khi shard chưa mở xong. Lúc mở kho, số `Read` đang bay chỉ được test canh. | Đọc code. |
| 5 | GHI CHÚ (cho chặng 6) | `recover.rs`, `replay_segment`; `segtab.rs`, `drop_image` | Segment đầu chuỗi mà không có bản ghi nào được nhận thì `durable < fill`, nên `drop_image` trả `false` và kho `Fatal` nếu chuỗi còn đi tiếp. Hiện không tới được: LSN 1 luôn nằm ở segment đầu. Khi điểm chạy lại lấy từ checkpoint, nó có thể nằm sau bản ghi cuối của một segment. | Đọc code, chưa dựng được ở chặng này. |

### Test đề xuất

1. `with_history(b"k", [put 1, put 2])`; ghi rác vào khối ngay sau `fill` của segment 1; lần đọc đầu của segment 1 trả lỗi; hoàn tất mọi thứ trừ `Read` xác minh, rồi hoàn tất nốt. Đòi `Ready` và `read_retries == 1`.
2. `overwritten(700)`; `hold_records()` cho tới khi có đúng `REPLAY_READS_MAX` lần đọc đang bay; `settle()`. Đòi `rec_total == last_lsn - first_lsn + 1` ở mọi segment có bản ghi. Hoặc thêm phép so này vào `check_records`.

## Các điểm đã soát kỹ

- **Chạy lại bất đồng bộ:** việc duyệt dừng trước bản ghi có khoá đang giữ và chưa đổi gì. `paused` luôn kéo theo ít nhất một `Read` xác minh đang bay, nên không treo; khi không có `Read` nào đang bay thì giới hạn không áp dụng. `end_replay` chỉ chạy khi `verify_reads == 0`, nên superblock và `Ready` tới sau mọi lần cài đặt. `epoch`, `prev_epoch` và `next_lsn` được cập nhật lúc nhận bản ghi, không phụ thuộc `Read`. D-25 vẫn `Fatal` trước mọi lần ghi.
- **PUT, DELETE bền trên key nguội:** `finish_durable` đòi cả `committed` và `Done`, và lấy thao tác ra khỏi bảng trước khi cài đặt, nên cài đặt, trả lời và nhả khoá đúng một lần. Lỗi đọc không làm hỏng lệnh. Chỉ mục đầy lúc cài đặt là `Fatal`, theo D-22.
- **Ứng viên hỏng cạnh một bản khớp trong RAM:** quyết định của tác giả đúng theo hợp đồng và INV-8. Ô chỉ đổi qua `replace`, nên bản hỏng không thể là bản cũ của chính key đó; không để lại hai ô, không mất key.
- **Ô hoặc segment đổi chỗ giữa lúc nộp và `ReadDone`:** khoá giữ các ô; ở chặng này không segment D0 nào được trả. `IoId` cũ bị bỏ qua.
- **Phép kiểm và test viết lại:** không thấy chỗ nào yếu đi. `a_chain_longer_than_ram_opens_with_every_key` mạnh hơn bản cũ. `stage4_get.rs` chỉ thêm hai tên bộ đếm.
- **Lỗi cấy `T-3.5-d`:** vẫn là lỗi cũ, cài ô trước khi bản ghi bền. `find_in_ram` được gọi lại vì `old` không còn là biến ở chỗ đó. Đối chiếu bằng mắt, không chạy lại.

## Đã kiểm những gì

- **Test ngẫu nhiên riêng** trên `Shard` thật và `SimDisk`: 2.500 seed, 15.829 lần crash (cả lúc đang mở), 1,99 triệu lệnh bền được xác nhận, 0,51 triệu GET, 268.629 lần đọc xác minh, 45.830 lần đọc hỏng thoáng qua, 812 `Sync` lỗi. Có key trùng tag, TTL, đóng kết nối, `Shutdown`, `Trim` không tác dụng, bốn kiểu thứ tự hoàn tất. Không vi phạm. Lần chạy đầu (6.000 seed) báo 345 seed hỏng; mọi seed tôi xem đều do bộ test tiêm lỗi vào lần đọc thứ hai của một segment, trái mô hình lỗi. Sửa bộ test rồi chạy lại với seed 0 đến 2.499 thì hết.
- **8 lỗi cấy của tôi** (mỗi lỗi: unit test, ba file test, 1.000 seed `durable-basic`, 1.000 seed test riêng):

| Lỗi | Nội dung | Kết quả |
|---|---|---|
| A | `span` bằng 0 trong `Pending::Replay` | bị bắt |
| B | xong ngay khi thấy bản khớp, không chờ `Read` còn lại | bị bắt |
| C | không cập nhật `prev_epoch` khi còn `Read` đang bay | chỉ `durable-basic` bắt (seed 50, INV-6) |
| D | quên `reread` khi dừng | **sống** (phát hiện 1) |
| E | bỏ D-25 khi còn `Read` đang bay | chỉ `stage4_verify` bắt |
| F | đếm bản ghi vào segment trước phép kiểm giới hạn | **sống** (phát hiện 2) |
| G | bản ghi hết hạn đang chờ được cài đặt như còn sống | chỉ `stage4_verify` bắt |
| H | ứng viên khác key làm quên `found` | bị bắt |

## Chưa kiểm được

- `ERR_FULL` và chỉ mục đầy: test ngẫu nhiên của tôi không chạm tới lần nào; chỉ đọc code và dựa vào test có sẵn.
- Đọc hỏng hai lần liên tiếp không nằm trong test ngẫu nhiên; dựa vào unit test của tác giả và một test tay (phát hiện 3).
- Đẩy ảnh D0 trong lúc chạy (T-4.3) chưa có, nên ứng viên nguội chỉ sinh ra khi mở lại kho.
