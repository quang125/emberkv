# Review T-3.3 và T-3.4

- **Commit:** `3701bb6` (T-3.3), `2eaf176` (T-3.4). Phạm vi `git diff 93694fb..2eaf176`.
- **Cổng chạy lại:** không chạy lại, theo yêu cầu (tác giả đã chạy qua).
- **Kết luận:** T-3.3 ĐẠT. T-3.4 ĐẠT. Không có `CHẶN`.

## Phát hiện

| # | Mức (CHẶN, NÊN SỬA, GHI CHÚ) | File:dòng | Vấn đề | Cách tái hiện |
|---|---|---|---|---|
| 1 | NÊN SỬA (T-3.4, sửa ở tài liệu trước) | [recover.rs:381](crates/emberkv-core/src/recover.rs:381), [recover.rs:438](crates/emberkv-core/src/recover.rs:438), [formats.md 7.6](docs/formats.md:233) | Một chỗ hỏng thật giữa log bị coi là cuối log. Mọi dữ liệu đã xác nhận nằm sau nó mất, shard vẫn sang `Ready`, không `Fatal`, không bộ đếm nào tăng. Ngay sau đó `Trim` xoá các segment phía sau và phần đuôi bị ghi đè, nên sửa được chỗ hỏng cũng không cứu lại được. Code làm đúng tài liệu (`formats.md` 7.6 bước 3; `architecture.md` 13.2 "Lỗi đọc khi chạy lại D0" và mục 18), và `sim.md` mục 9 nói rõ lỗi này nằm ngoài mô hình, nên không phải `CHẶN`. Nhưng phân biệt được với vết rách, không tốn I/O và không đổi định dạng: xem "Đề xuất cho phát hiện 1". Cần `D-n` vì đổi luật ở 7.6. | 1.100 PUT bền đã `OK`, value 100 byte, mỗi lệnh một commit; lật 1 bit rồi mở lại. Lật ở phần đầu segment 0: còn 0 bản ghi. Ở khối 100 của segment 0: còn 100. Ở phần đầu segment 1: còn 256. Sau đó lật bit trở lại và mở lần nữa: chỉ được 256 đến 512 bản ghi. Đã chạy. |
| 2 | GHI CHÚ (T-3.4) | [recover.rs:138](crates/emberkv-core/src/recover.rs:138) | Vùng đọc ra toàn byte 0 được coi là trống và không được đọc lại (đúng 13.2). Nếu lần đọc đầu trả nhầm 0 cho một khối, log bị cắt ở đó như phát hiện 1, dù đĩa còn nguyên. Mô hình lỗi ở `sim.md` mục 4 chỉ có lật bit và lỗi đọc, nên nằm ngoài phạm vi. Phép kiểm ở phát hiện 1 bắt được phần lớn: khi nó báo mà segment chưa đọc lại thì đọc lại, vẫn báo thì `Fatal`. | Test ngẫu nhiên, đổi một khúc 512 byte của lần đọc đầu thành 0: sai ở 3 trong 18 nhóm seed (ví dụ seed 4567). Không có lỗi này thì 0 lỗi. |
| 3 | GHI CHÚ (T-3.3) | [ops.rs:862](crates/emberkv-core/src/ops.rs:862), [decisions.md D-22](docs/decisions.md:179) | Chỉ mục đầy ở bước cài đặt là `Fatal` không trả lời. Cách này đúng: bản ghi đã bền, `OK` hay `ERR_FULL` đều sai. Tải thường không tới được: giới hạn là 2^32 − 1 bucket tràn, 256 GiB chỉ mục cho một shard. Nhưng D-22 và mục 9.3 bước 4 không nói tới trường hợp này. Nếu chỉ mục đầy toàn key bền thì lần mở lại cũng `Fatal` mãi, vì chạy lại gặp đúng bản ghi đó. Nên thêm một câu vào D-22; muốn chặn hẳn thì `index_has_room` đếm cả số PUT chèn mới đang chờ commit. | Test có sẵn `a_slot_lost_during_the_commit_is_fatal_and_not_a_false_reply` (chỉ mục bị hạ giới hạn). Con số 256 GiB tính từ `OVF_BUCKETS_MAX`. |
| 4 | GHI CHÚ (T-3.3) | [stats.rs](crates/emberkv-core/src/stats.rs), [stage-3.md:153](docs/stages/stage-3.md:153) | "Chạm file" của T-3.3 thiếu `stats.rs` dù Hợp đồng đòi thêm bộ đếm; của T-3.4 thiếu `check.rs`, `stats.rs`, `lib.rs`. Commit không nêu. Chỉ cần sửa danh sách trong spec. | `git show --stat 3701bb6 2eaf176`. |

### Đề xuất cho phát hiện 1

Chỉ thấy một bản ghi có `lsn` cao hơn thì **không** đủ để kết luận: một lô rách lỗ chỗ để lại đúng những bản ghi như vậy, cùng epoch, và lô đầu của lần chạy sau cũng vậy với epoch cao hơn.

Dấu hiệu đủ là **ranh giới giữa hai lô**. Trong một lô, các bản ghi trong cùng segment nằm liền nhau. Bản ghi `L` kết thúc ở giữa khối, còn `L + 1` cùng epoch nằm ở đầu khối kế, nghĩa là hai bản ghi thuộc hai lô. Lô sau chỉ được nộp sau `SyncDone` của lô trước (INV-17), nên mọi LSN tới `L` đã bền. Nếu `L >= want` lúc chuỗi kết thúc thì có dữ liệu bền bị thiếu: đọc lại segment nếu chưa, vẫn vậy thì `Fatal` trước khi ghi superblock.

Phép kiểm chạy ở đầu `end_replay`, trên hai bộ đệm đã có trong RAM (segment cuối của chuỗi và segment kế vừa đọc): từ offset 64 và từng đầu khối, duyệt các bản ghi liền nhau có LSN liên tiếp và cùng epoch, rồi xét bản ghi ở đầu khối kế. Khoảng 30 dòng.

Đã thử bản mẫu này (chưa có bước đọc lại trước khi `Fatal`):

- Báo oan: 0 trong 2.000 seed ngẫu nhiên, 10.951 lần crash cộng 5.653 lần crash quanh lúc mở, có lô vắt qua hai segment và `Trim` không tác dụng.
- Bắt được 11 trong 12 trường hợp lật một bit (ba cỡ value, bốn vị trí). Trường hợp lọt có mọi bản ghi dài đúng một khối, nên không có phần đệm làm dấu.
- Không bắt được khi sau chỗ hỏng không có ranh giới lô nào trong hai segment đó, ví dụ hỏng ở lô áp chót.

Muốn phủ phần còn lại thì cần đổi định dạng: ghi `next_lsn` lúc mở vào phần dự trữ của superblock, và ghi khoảng cách từ `first_lsn` tới `durable_lsn` lúc mở segment vào 4 byte dự trữ của phần đầu segment D0. Có thể để sau.

## Các điểm đã soát kỹ

- **Thứ tự nối, ghi, sync, cài đặt, trả lời:** `Reply` `OK` chỉ ra từ `finish_durable`, và hàm này chỉ chạy cho LSN không lớn hơn `durable_lsn` sau `SyncDone`. Khoá giữ từ lúc nối tới sau khi trả lời; hàng đợi chạy theo thứ tự tới, dừng khi có thao tác giữ lại khoá. Lệnh được lấy khỏi hàng nhận LSN lớn hơn `durable_lsn` đang xử lý nên không bị trả lời sớm.
- **Lỗi ghi hoặc sync:** `Fatal`, sang `Stopped`, không còn hành động nào sau đó. Lô đã ghi mà chưa sync không được xác nhận.
- **`ERR_FULL`:** mọi điều kiện từ chối (mức dự trữ, chỗ trong chỉ mục, RAM) được xét trước khi nối. Với hai ngưỡng `RESERVE_PUT` và `RESERVE_DELETE`, `reserve_ssd` của D0 không thể thất bại sau khi đã đẩy khẩn, nên không có lệnh bị từ chối mà đã đẩy mất dữ liệu cache.
- **Địa chỉ giữ chỗ:** segment 0 nay là segment D0 thật, nhưng offset `SEG_SIZE - 8` không bản ghi nào bắt đầu được. Ô giữ chỗ không sống qua một lời gọi, và không bước nào giữa chừng sửa `rec_live` hay đọc bản ghi qua nó.
- **Superblock và `Trim`:** không có gì được ghi trước superblock mới. `Ready` và `Trim` chỉ ra sau `SyncDone` của nó. Superblock mới luôn vào bản không được chọn. `Trim` chỉ phủ segment `Free`, tức ngoài chuỗi và không phải segment đặt trước.
- **Dữ liệu đọc lên mà chưa chắc đã bền** (tiến trình chết nhưng máy không mất điện): `Sync` của superblock trước `Ready` cũng phủ nó.

## Đã kiểm những gì

- **Crash ngẫu nhiên trên `Shard` thật và `SimDisk`** (test tạm, bộ điều khiển và mô hình viết riêng). Có PUT, DELETE, TTL, GET của cả hai nhóm trên 11 key, trong đó 3 cặp trùng (bucket, tag); `nbuckets` 1, 2 hoặc 64; I/O hoàn tất theo thứ tự ngẫu nhiên; đóng kết nối; `Shutdown` giữa commit; `Write` và `Sync` lỗi; đọc lỗi và lật bit ở lần đọc đầu lúc mở; crash lúc đang mở và crash đôi; `Trim` không tác dụng; năm kiểu số phận.
  - Kết quả: 7.600 seed, 41.779 lần crash, thêm 21.816 lần crash quanh lúc mở, 8,57 triệu lệnh bền được xác nhận, 16.347 lô vắt qua hai segment, 4.285 lần lỗi ghi. Không vi phạm trong mô hình lỗi của `sim.md`.
  - Có 1.894 lần chạy kết thúc với RAM dùng ít nhất 31 trong 32 segment, và các kho đó mở lại được. Hàng triệu `ERR_FULL` vì hết SSD hoặc RAM: không value nào bị từ chối xuất hiện lại.
  - Mô hình so từng key với tập trạng thái được phép (lệnh xác nhận gần nhất hoặc lệnh tới sau nó), đòi đúng một trả lời cho mỗi lệnh và đúng thứ tự theo key, và đòi nhóm cache rỗng sau khi mở lại. `check_quick` chạy sau mỗi lượt (thưa hơn ở seed nặng), `check_invariants` định kỳ.
- **8 mutant**, đều bị test có sẵn bắt: bỏ kiểm `epoch`; không xoá đuôi ảnh; không ghi nhận epoch của bản ghi bị loại; `Ready` trước `Sync` của superblock; vào segment kế mà không đòi bản ghi đầu; không giữ khoá; không nhảy tới khối kế sau vết rách; bỏ qua `SyncDone` lỗi. Test ngẫu nhiên của tôi bắt được 5; bỏ kiểm `epoch` chỉ lộ ở 2 trong 16 nhóm của 800 seed, khớp với cảnh báo trong spec về `T-3.5-f`.
- **Nghiệm thu:** T-3.3 mục 1 đến 16 và T-3.4 mục 1 đến 25 đều có test tương ứng (đối chiếu theo chú thích và tên test, không chạy từng cái riêng).
- **R4 và D-21 bằng mắt:** phần code mới không có I/O, đồng hồ, số ngẫu nhiên hay luồng.

## Chưa kiểm được

- Superblock mới nhất hỏng sau khi đã có bản ghi của lần chạy đó: không nằm trong bộ ngẫu nhiên, chỉ dựa vào test có sẵn của nghiệm thu 17.
- Kho mở lại với `ram_segs` nhỏ hơn lần trước: chỉ đọc code và test có sẵn; `Fatal` và không ghi gì.
- Kịch bản `durable-basic` và các lỗi cấy của T-3.5 chưa có trên nhánh này.
