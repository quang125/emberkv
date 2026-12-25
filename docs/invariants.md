# Bất biến

Bất biến là điều phải luôn đúng. Mỗi bất biến có một ID không đổi, một cách kiểm bằng máy, và chặng mà từ đó nó có hiệu lực. Thêm, sửa hay nới một bất biến cần một `D-n`. Hiện có 24 bất biến, INV-1 đến INV-24.

Cột "Kiểm bằng" dùng các từ: **mô hình** (so trả lời với mô hình tham chiếu, `sim.md` mục 6.1 đến 6.3 và 6.7), **cấu trúc** (`check_invariants` và `check_quick`, `sim.md` mục 6.4), **đĩa giả** (`SimDisk` tự kiểm và `Runner` kiểm nội dung đĩa, `sim.md` mục 3), **tất định** (mỗi seed chạy hai lần cho cùng `digest`, `sim.md` mục 6.5), **đủ trả lời** (`sim.md` mục 6.6), **lint** (`scripts/lint-core.sh`), **test** (unit test hoặc test tích hợp).

## Nhóm A: điều người dùng thấy

| ID | Bất biến | Kiểm bằng | Từ chặng |
|---|---|---|---|
| INV-1 | Mọi lệnh PUT hoặc DELETE nhóm bền đã trả `OK` vẫn còn hiệu lực sau mọi crash và khôi phục | mô hình | 3 |
| INV-2 | GET không bao giờ trả value của một key khác hoặc của nhóm khác | mô hình | 2 |
| INV-3 | GET không bao giờ trả một bản cũ hơn bản mới nhất đã tới shard trước nó trên cùng key | mô hình | 2 |
| INV-4 | Khi kho mở lại bằng đường khôi phục sau crash, mọi key nhóm cache là `NOT_FOUND` cho tới khi được ghi lại | mô hình | 3 |
| INV-5 | GET không bao giờ trả một bản ghi đã hết hạn theo thời gian của kho (`architecture.md` mục 4.1) | mô hình | 2 |
| INV-6 | Các lệnh trên cùng một key có hiệu lực theo đúng thứ tự tới. Sau crash, trạng thái mỗi key bền là kết quả của lệnh đã xác nhận gần nhất hoặc của một lệnh tới sau nó | mô hình: báo khi GET trả value của một lệnh ghi tới sau nó, hoặc khi trạng thái sau crash không ứng với lệnh ghi nào được phép (ví dụ value của một lệnh đã nhận mã lỗi) | 2 cho phần GET, 3 cho phần sau crash |
| INV-22 | Mỗi request hợp lệ về khung nhận đúng một response, trừ khi kết nối đóng trước | đủ trả lời (`sim.md` mục 6.6) | 2 |
| INV-23 | Shard chỉ trả một mã lỗi trong đúng hoàn cảnh cho phép, và mỗi lệnh nhận đúng loại trả lời của nó (`sim.md` mục 6.7) | mô hình | 2 |

## Nhóm B: cấu trúc bên trong

| ID | Bất biến | Kiểm bằng | Từ chặng |
|---|---|---|---|
| INV-7 | Mỗi ô khác rỗng trỏ tới một bản ghi hợp lệ, có băm rơi đúng bucket, đúng tag và đúng nhóm của ô, và segment của nó không ở trạng thái `Free` hay `Reserved` | cấu trúc | 2 |
| INV-8 | Không có hai ô cùng trỏ tới bản ghi của một (nhóm, key) | cấu trúc | 2 |
| INV-9 | Bản gốc của mọi bản sao nóng đang được ô trỏ tới đều tồn tại, hợp lệ, cùng key, và nằm trong segment chưa bị trả (chỉ nhóm bền có bản sao nóng) | cấu trúc | 4 |
| INV-15 | Số segment RAM đang dùng không vượt `ram_segs` (cách đếm ở `architecture.md` mục 8.1) | cấu trúc | 2 |
| INV-16 | Số segment SSD đang dùng không vượt `ssd_segs`; các mức dự trữ ở `architecture.md` mục 7.2 được tôn trọng | cấu trúc: mọi segment SSD đang dùng có `free_at_alloc > reserve_at_alloc`, hai trường của `SegMeta` ghi lúc cấp (số segment rỗi, và mức dự trữ áp cho dòng của nó: CKPT là 0; D1, D2 là `RESERVE_CKPT`; D0 là `RESERVE_CLEAN`; dòng C là `RESERVE_PUT`) | 3 |
| INV-18 | Bản ghi mà một ô nhóm bền trỏ tới (đi qua `home` nếu là bản sao nóng) luôn có một bản đã fsync, cùng key và cùng `lsn`, nằm trong một segment chưa bị dùng lại | cấu trúc | 3 |
| INV-21 | Shard từ chối mọi key không thuộc mình bằng `ERR_WRONG_SHARD` | test | 8 |
| INV-24 | Trong lúc một khoá theo key bị giữ, chỉ thao tác đang giữ khoá được đổi, gỡ hay chuyển các ô thuộc khoá đó | cấu trúc: với mọi thao tác đang giữ khoá, mọi địa chỉ ứng viên mà nó đang ghi nhớ (`cur` của `GetCold`; `found` và `old` của `Verify`) vẫn có một ô thuộc khoá đó trỏ tới | 4 |

## Nhóm C: đĩa và độ bền

| ID | Bất biến | Kiểm bằng | Từ chặng |
|---|---|---|---|
| INV-10 | Trong một lần chạy (từ lúc mở tới lúc dừng hoặc crash), một khối thuộc vùng segment của file (offset từ `SEG_BASE`) đã được nộp lệnh ghi thì không được nộp lệnh ghi lần nữa, cho tới khi segment của nó được trả (`Trim`). Vùng superblock được ghi lại tự do | đĩa giả | 3 |
| INV-11 | LSN của các bản ghi liên tiếp trong chuỗi D0 tăng đúng 1 và `epoch` không giảm; `ckpt_lsn <= install_mark <= durable_lsn < next_lsn`; segment kế tiếp của segment D0 đang mở ở trạng thái `Reserved`; mọi segment D0 từ segment chạy lại trở đi không ở `PendingFree` hay `Free` | cấu trúc, test | 3 (`install_mark` có từ chặng 6) |
| INV-12 | Trong một lần chạy, một segment D0, D1, D2 chỉ rời trạng thái `Sealed` qua thủ tục dọn; nó chỉ vào `PendingFree` khi `last_lsn` không lớn hơn `ckpt_lsn` của checkpoint bền gần nhất; không ô nào và không `home` nào trỏ vào segment `PendingFree`; và nó chỉ được dùng lại sau khi có một checkpoint bền bắt đầu sau lúc nó vào `PendingFree` | cấu trúc | 7 |
| INV-17 | Mỗi shard có tối đa một commit đang chạy. Lệnh bền chỉ được trả `OK` sau `SyncDone` phủ LSN của nó | cấu trúc, mô hình | 3 |
| INV-19 | Luôn có ít nhất một superblock hợp lệ trên đĩa. Một checkpoint chỉ có hiệu lực sau khi superblock trỏ tới nó đã được fsync | đĩa giả (trước mỗi crash và sau mỗi `SyncDone`, `Runner` giải mã hai superblock trên phần đã bền và đòi ít nhất một bản hợp lệ; máy phát `Fatal` trong lúc mở lại, sau crash hay sau tắt êm, cũng là vi phạm), mô hình | 3 cho vế đầu, 6 cho vế sau |
| INV-20 | Sau khởi động ấm, superblock với `clean = 0` được fsync trước khi shard nhận request | cấu trúc, mô hình | 6 |

## Nhóm D: tính chất của code

| ID | Bất biến | Kiểm bằng | Từ chặng |
|---|---|---|---|
| INV-13 | Cùng cấu hình và cùng chuỗi sự kiện thì lõi phát ra cùng chuỗi hành động, giống tới từng byte | tất định (`sim.md` mục 6.5) | 1 |
| INV-14 | `emberkv-core` không dùng `std::fs`, `std::net`, `std::thread`, `std::time::Instant`, `std::time::SystemTime`, `std::collections::HashMap`, `std::collections::HashSet`, `rand`, và không có `unsafe` | lint | 0 |

## Điều không phải bất biến

Ghi ra để không ai cố bảo vệ chúng:

- Nhóm cache không hứa giữ bất cứ bản ghi nào. Một key cache có thể biến mất bất cứ lúc nào, kể cả ngay sau khi PUT trả `OK`.
- `rec_live` của segment và các bộ đếm trong `Stats` không cần chính xác.
- Thứ tự trả lời giữa các key khác nhau trên một kết nối không được bảo đảm.
- Khi đồng hồ hệ thống bị vặn lùi giữa hai lần chạy, thời gian của kho đứng yên ở `wall_floor` cho tới khi đồng hồ thật vượt qua nó. `wall_floor` trên đĩa chỉ được cập nhật khi ghi superblock, nên một bản ghi hết hạn trong khoảng từ lần ghi superblock cuối tới lúc crash có thể sống lại sau một lần vặn lùi.
